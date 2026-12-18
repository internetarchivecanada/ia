use crate::stall;
mod parallel;
mod slots;
pub mod zip;

pub use parallel::MAX_CONNECTIONS_PER_FILE;
pub use slots::{default_slot_dir, BudgetDrop, ServerSlots, MAX_CONNECTIONS_PER_SERVER};

// The multipart upload locks live under the same cache root.
pub(crate) use slots::default_cache_root;

use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use futures::StreamExt;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use crate::client::IaClient;
use crate::error::{IaError, Result};
use crate::files::FileFilter;
use crate::types::FileMetadata;

/// Validate that a file name from server metadata produces a safe download path.
///
/// Rejects:
/// - Parent directory traversal (`..`)
/// - Absolute paths (`/etc/passwd`)
/// - Windows prefix paths (`C:\`)
/// - Null bytes
/// - Control characters (0x00-0x1F)
/// - Empty names
///
/// Allows:
/// - Nested paths (`subdir/file.txt`) — legitimate for IA items
/// - Normal filenames with spaces, unicode, etc.
///
/// Uses both component-level validation and belt-and-suspenders normalized
/// path check to defend against edge cases.
pub fn validate_download_path(dest_dir: &Path, file_name: &str) -> Result<PathBuf> {
    if file_name.is_empty() {
        return Err(IaError::PathTraversal {
            path: file_name.to_string(),
            dest_dir: dest_dir.display().to_string(),
        });
    }

    // Reject null bytes
    if file_name.contains('\0') {
        return Err(IaError::PathTraversal {
            path: file_name.to_string(),
            dest_dir: dest_dir.display().to_string(),
        });
    }

    // Reject control characters (0x00-0x1F)
    if file_name.bytes().any(|b| b < 0x20) {
        return Err(IaError::PathTraversal {
            path: file_name.to_string(),
            dest_dir: dest_dir.display().to_string(),
        });
    }

    let path = Path::new(file_name);

    // Validate each component — reject traversal and absolute paths
    for component in path.components() {
        match component {
            Component::Normal(_) => {} // OK
            Component::CurDir => {}    // "." is harmless, normalized away
            Component::ParentDir => {
                return Err(IaError::PathTraversal {
                    path: file_name.to_string(),
                    dest_dir: dest_dir.display().to_string(),
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(IaError::PathTraversal {
                    path: file_name.to_string(),
                    dest_dir: dest_dir.display().to_string(),
                });
            }
        }
    }

    let joined = dest_dir.join(file_name);

    // Belt-and-suspenders: verify the normalized path starts with dest_dir.
    // This catches edge cases that component iteration might miss.
    let normalized = normalize_path(&joined);
    let normalized_dest = normalize_path(dest_dir);
    if !normalized.starts_with(&normalized_dest) {
        return Err(IaError::PathTraversal {
            path: file_name.to_string(),
            dest_dir: dest_dir.display().to_string(),
        });
    }

    Ok(joined)
}

/// Normalize a path without requiring it to exist (unlike `canonicalize()`).
///
/// Resolves `.` and `..` components logically. Used as a belt-and-suspenders
/// check alongside component-level validation.
fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    normalized
}

/// Options for downloading files.
///
/// The struct is `#[non_exhaustive]`, so fields may be added without a
/// breaking change. Outside this crate that rules out struct expressions,
/// `..Default::default()` included: start from [`DownloadOpts::default()`]
/// and assign the fields to change.
///
/// ```compile_fail,E0639
/// let opts = ia_core::download::DownloadOpts { retries: 3, ..Default::default() };
/// ```
///
/// ```
/// let mut opts = ia_core::download::DownloadOpts::default();
/// opts.retries = 3;
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DownloadOpts {
    /// Destination directory.
    pub destdir: PathBuf,
    /// Whether to create item subdirectory.
    pub no_directories: bool,
    /// Decide skips by md5: a local file is skipped when its md5 matches
    /// the item metadata, instead of when its size and mtime match. This
    /// reads every local file in full. It does not affect
    /// [`verify`](Self::verify).
    pub checksum: bool,
    /// Compare the md5 of the downloaded bytes with the item metadata
    /// before the file is renamed into place (default `true`).
    ///
    /// The md5 is computed from the stream as it is written; a resumed
    /// download first reads the bytes already in the `.part`. A file whose
    /// metadata has no md5, or an empty one, and `{identifier}_files.xml`,
    /// whose recorded md5 can never match, are not verified. On a mismatch
    /// the download fails with [`IaError::ChecksumMismatch`] and its bytes
    /// are kept as `<name>.md5-mismatch`.
    pub verify: bool,
    /// Maximum retries per file.
    pub retries: usize,
    /// Don't set file mtime from server.
    pub no_timestamps: bool,
    /// Dry run (don't download, just report).
    pub dry_run: bool,
    /// File filter.
    pub filter: FileFilter,
    /// Increment archive.org's public view counter on each fetch.
    ///
    /// `false` (default) sends `cnt=0` with every download request so the
    /// public view counter is not incremented. Set to `true` to omit the
    /// `cnt` parameter entirely — archive.org only counts a view when the
    /// `cnt` query parameter is absent (any value, including `cnt=1`,
    /// suppresses counting).
    pub count_views: bool,
    /// Minimum throughput in bytes per second before a stream is judged
    /// stalled; `0` disables the check.
    ///
    /// Once a stream is 30 s old, its average over the last 60 s, or over
    /// its whole life while younger than that, is compared with this floor
    /// once a second. Below it, the
    /// stream is abandoned and the file re-requested with `Range` from the
    /// bytes already on disk, exactly as a body-stream error is handled.
    /// Stalls have their own budget, capped at [`retries`](Self::retries);
    /// when it is spent the file fails with [`IaError::DownloadStalled`].
    /// The default is 10 KiB/s.
    pub min_speed: u64,
    /// Whether the run downloads exactly one file (#16). Only then is a large
    /// file split into byte ranges; a run of more than one file, in one item
    /// or across items, fetches every file whole, at most
    /// [`MAX_CONNECTIONS_PER_SERVER`] at a time per datanode.
    ///
    /// The default is `false`: only the caller knows the whole run, so it
    /// sets this when the run is one file. [`download_item_with_metadata`]
    /// clears it unless the item's filter selects exactly one file. The
    /// count is of files selected, before any is skipped as already on
    /// disk, so a run that selects two files and finds one present still
    /// fetches the other whole.
    pub one_file_run: bool,
    /// How many connections fetch one large file at once (#16), each
    /// carrying one stream of `Range` requests over HTTP/1.1. Applies only
    /// when [`one_file_run`](Self::one_file_run) is set.
    ///
    /// A file of 256 MiB or more is cut into 64 MiB parts, which the streams
    /// take in turn, each with one `Range` request. The first request goes
    /// alone: unless it is answered with a 206 for the range asked for, the
    /// file is fetched on one stream. With `None` (the default) the number
    /// of streams is chosen when the file starts: `min(8, parts still to
    /// fetch, 1 + room)`, where room is the slots free on its datanode after
    /// one for every other file about to start, so a file splits only into
    /// connections the budget already allows and files go before ranges.
    /// `Some(1)` (or `Some(0)`) never splits; `Some(n)` pins `n` streams,
    /// a value above [`MAX_CONNECTIONS_PER_FILE`] being treated as that, each
    /// waiting for its slot. Progress is kept beside the `.part` file in
    /// `<name>.part.json`, so an interrupted download resumes per part.
    /// [`min_speed`](Self::min_speed) and [`retries`](Self::retries) apply
    /// to each stream; a stream whose retries are spent fails the file with
    /// [`IaError::RangeFailed`]. The md5 is checked in one pass over the
    /// assembled file.
    pub connections_per_file: Option<usize>,
    /// The connection budget per datanode, shared by every download that
    /// clones these options (see [`ServerSlots`]): at most
    /// [`MAX_CONNECTIONS_PER_SERVER`] connections to one server at once,
    /// counting every connection, whole files and byte ranges alike, halved
    /// for the rest of the run when the server answers 429 or a 5xx and
    /// grown back by one per calm minute.
    ///
    /// Every request takes a slot on the server it lands on (the datanode
    /// after the `/download/` redirect, or the request's own host) and keeps
    /// it until its response is dropped; a request that finds its server
    /// full waits for a slot, and nothing is refused. The default keeps the
    /// budget within the process; [`ServerSlots::across_processes`] shares
    /// it with every other process using the same slot files.
    pub server_slots: ServerSlots,
    /// The stop of the whole run, shared by every download that clones
    /// these options, as [`DownloadOpts::server_slots`] is. A `429` whose
    /// `Retry-After` is over the 429 rule's cap
    /// ([`crate::retry::RATE_LIMIT_MAX_WAIT`], 10 minutes) on any file,
    /// range or item metadata read stops it
    /// ([`crate::rate_limit::RateLimiter::stop`]), as the batch commands
    /// stop: no download request is sent after that, the file that got the
    /// `429` fails with [`IaError::RateLimited`], requests already sent
    /// finish, and a file the stop kept from finishing is left out of
    /// [`ItemDownloadResult::results`] and counted in
    /// [`ItemDownloadResult::files_stopped`]. [`download_item`] returns
    /// [`IaError::Interrupted`] when the run was stopped before the item
    /// was started.
    pub stop: crate::rate_limit::RateLimiter,
    /// The datanode pair of the item being downloaded, set per item by
    /// [`download_item_with_metadata`] from its metadata: requests to either
    /// host take slots on the pair (see `slots::Datanodes`).
    pub(crate) datanodes: Option<Arc<slots::Datanodes>>,
    /// The item's other files at this file's working paths, set per file
    /// by [`download_item_with_metadata`], and whether they refuse it,
    /// decided by the first attempt that passes the skip checks (#270; see
    /// [`working_path_refusal`]).
    pub(crate) working_path_check: Option<Arc<WorkingPathCheck>>,
}

/// [`DownloadOpts::retries`] by default, and for a zip listing or member
/// fetched without options.
pub(crate) const DEFAULT_RETRIES: usize = 5;

impl Default for DownloadOpts {
    fn default() -> Self {
        Self {
            destdir: PathBuf::from("."),
            no_directories: false,
            checksum: false,
            verify: true,
            retries: DEFAULT_RETRIES,
            no_timestamps: false,
            dry_run: false,
            filter: FileFilter::default(),
            count_views: false,
            min_speed: 10 * 1024,
            one_file_run: false,
            connections_per_file: None,
            server_slots: ServerSlots::default(),
            stop: crate::rate_limit::RateLimiter::new(),
            datanodes: None,
            working_path_check: None,
        }
    }
}

impl DownloadOpts {
    /// These options for requests to `item`: when its metadata names both
    /// of its datanodes (`d1`, `d2`), a request that lands on either takes
    /// its slot from the pair's one budget of
    /// [`MAX_CONNECTIONS_PER_SERVER`]. The item functions do this
    /// themselves; it is for callers that request an item's files by other
    /// means, such as the zip functions in [`zip`].
    #[must_use]
    pub fn for_item(&self, item: &crate::types::ItemMetadata) -> Self {
        let mut opts = self.clone();
        opts.datanodes = slots::Datanodes::of(item).map(Arc::new);
        opts
    }
}

/// Progress information for a single file download.
#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub identifier: String,
    pub file_name: String,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
    pub status: DownloadStatus,
}

/// Status of a file download.
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadStatus {
    /// Fetching item metadata. Emitted before `Enumerated` so the UI can
    /// show activity during the 5-15 s metadata round-trip instead of
    /// appearing frozen on `Pending`.
    Resolving,
    /// Item metadata fetched; reports total file count and bytes for the item.
    Enumerated {
        files_count: usize,
        bytes_total: u64,
    },
    Starting,
    Downloading,
    Verifying,
    Complete,
    Skipped(String),
    Failed(String),
}

/// Result of a single file download.
#[derive(Debug)]
pub struct FileDownloadResult {
    pub file_name: String,
    pub bytes: u64,
    pub status: DownloadStatus,
    pub elapsed: Duration,
}

/// Ensure a `/download/` URL carries the `cnt=0` query parameter so archive.org
/// does not increment the public view counter for the requested file.
///
/// Appends `?cnt=0` (or `&cnt=0` if the URL already has a `?` separator) when
/// `cnt=` is not present. The IA-specific `…/file.jp2&ext=jpg` quirk (an
/// `&ext=` segment without a preceding `?`) is preserved as part of the path —
/// in that case we still append `?cnt=0`.
///
/// If the URL already includes any `cnt=` value it is preserved as-is, since
/// archive.org's view-counter is suppressed by the *presence* of the `cnt`
/// parameter — to re-enable view counting the parameter must be omitted
/// entirely.
pub(crate) fn ensure_cnt_zero(url: &str) -> String {
    if url.contains("?cnt=") || url.contains("&cnt=") {
        return url.to_string();
    }
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}cnt=0")
}

/// Extract the complete length from a `Content-Range` header value.
///
/// Accepts the two forms RFC 9110 allows for the `bytes` unit,
/// `bytes <first>-<last>/<complete-length>` and `bytes */<complete-length>`,
/// and returns `None` when the complete length is `*` (the server does not
/// know it), when the unit is not `bytes`, or when the value does not parse.
///
/// ```text
/// "bytes 13-21/22"  -> Some(22)
/// "bytes */22"      -> Some(22)
/// "bytes 13-21/*"   -> None
/// ```
#[must_use]
fn parse_content_range_total(value: &str) -> Option<u64> {
    let (unit, range_and_total) = value.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (_range, total) = range_and_total.trim().rsplit_once('/')?;
    total.trim().parse().ok()
}

/// Extract the first and last byte from a `Content-Range` header value of
/// the form `bytes <first>-<last>/<complete-length>`, whatever the complete
/// length. `None` for the `bytes */<complete-length>` form, another unit,
/// or a value that does not parse.
///
/// ```text
/// "bytes 13-21/22"  -> Some((13, 21))
/// "bytes 13-21/*"   -> Some((13, 21))
/// "bytes */22"      -> None
/// ```
#[must_use]
fn parse_content_range_span(value: &str) -> Option<(u64, u64)> {
    let (unit, range_and_total) = value.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, _total) = range_and_total.trim().rsplit_once('/')?;
    let (first, last) = range.trim().split_once('-')?;
    let (first, last) = (first.trim().parse().ok()?, last.trim().parse().ok()?);
    (first <= last).then_some((first, last))
}

/// How many times a download re-requests after a body-stream error before
/// the error ends the attempt: per call of [`download_file`] on one stream,
/// per stream on parallel ranges.
///
/// Real-world incident (us-supreme-court, 2026-04-22): 39 body-stream
/// decode errors bypassed the retry middleware entirely, dropping items the
/// server would have happily served a few seconds later.
const MAX_STREAM_RETRIES: usize = 3;

/// The wait before body-stream re-request `attempt` (counted from 1):
/// 0.5 s, 1.5 s, 4.5 s.
fn stream_retry_backoff(attempt: usize) -> Duration {
    Duration::from_millis(500 * 3u64.saturating_pow(attempt.saturating_sub(1) as u32))
}

/// The `Range` header a download request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByteRange {
    /// `bytes=N-`: from byte N to the end, to resume a `.part`.
    From(u64),
    /// `bytes=first-last`: one part of a parallel download.
    Span { first: u64, last: u64 },
}

impl ByteRange {
    fn header_value(self) -> String {
        match self {
            ByteRange::From(offset) => format!("bytes={offset}-"),
            ByteRange::Span { first, last } => format!("bytes={first}-{last}"),
        }
    }
}

/// Whether a file's metadata `size` cannot be trusted by construction.
///
/// `{identifier}_files.xml` lists every file in the item, including
/// itself, so its own size is recorded before the final bytes exist and
/// never matches what the server sends. Nothing else is exempt.
#[must_use]
fn is_size_unknowable(identifier: &str, file_name: &str) -> bool {
    file_name.strip_prefix(identifier) == Some("_files.xml")
}

/// Whether the downloaded bytes of `file` are compared with its md5 before
/// the rename.
///
/// Off with [`DownloadOpts::verify`] unset. Otherwise every file is
/// verified except one whose metadata has no md5, or an empty one (nothing
/// to compare with), and `{identifier}_files.xml`, whose recorded md5 is
/// unknowable for the same reason as its size (see [`is_size_unknowable`]).
/// Neither is an error: the file completes on the size check alone.
fn verifies(opts: &DownloadOpts, identifier: &str, file: &FileMetadata) -> bool {
    if !opts.verify {
        return false;
    }
    if file.md5.as_deref().is_none_or(str::is_empty) {
        debug!(file = %file.name, "no md5 in the item metadata; not verifying");
        return false;
    }
    if is_size_unknowable(identifier, &file.name) {
        debug!(file = %file.name, "the item's own file list; not verifying its md5");
        return false;
    }
    true
}

/// Fail before writing anything when a 206's `Content-Range` total disagrees
/// with the size in the item's metadata.
///
/// The server and the metadata describe the same file; if they disagree
/// about its length, retrying will not reconcile them, so this is the
/// permanent [`IaError::ServerSizeMismatch`]. Only 206 responses are
/// checked here; a 416's `Content-Range` is handled by
/// [`range_not_satisfiable`]. A total of `*`, a missing metadata
/// size, and `{identifier}_files.xml` (see [`is_size_unknowable`]) are all
/// skipped.
fn check_content_range(
    response: &reqwest::Response,
    identifier: &str,
    file: &FileMetadata,
) -> Result<()> {
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Ok(());
    }
    let Some(metadata_size) = file.size else {
        return Ok(());
    };
    if is_size_unknowable(identifier, &file.name) {
        return Ok(());
    }
    let server_size = response
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range_total);
    match server_size {
        Some(server_size) if server_size != metadata_size => Err(IaError::ServerSizeMismatch {
            file: file.name.clone(),
            metadata_size,
            server_size,
        }),
        _ => Ok(()),
    }
}

/// Refuse a 206 that does not start at `offset`, the first byte a
/// single-stream request asked for (`Range: bytes=<offset>-`), before any
/// of its body is written.
///
/// Its bytes belong elsewhere in the file: appended at `offset` they would
/// make a wrong file of the right length, which only the md5 check, when
/// the file is verified, would catch. A 206 with no parseable
/// `Content-Range` cannot be placed either. Both are the retryable
/// [`IaError::ResumeFailed`], so the request is sent again from the bytes
/// on disk, as the parallel-range path sends again an answer for another
/// range (`parallel::answers_span`). Any other status passes.
fn check_range_start(response: &reqwest::Response, file: &FileMetadata, offset: u64) -> Result<()> {
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Ok(());
    }
    let content_range = response
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok());
    match content_range.and_then(parse_content_range_span) {
        Some((first, _)) if first == offset => Ok(()),
        _ => Err(IaError::ResumeFailed {
            file: file.name.clone(),
            reason: format!(
                "the server answered 206 with Content-Range {} to a request for bytes {offset}-",
                content_range.unwrap_or("(none)")
            ),
        }),
    }
}

/// Fetch a response from archive.org with auth, manual redirect following, and SSRF guard.
///
/// Handles:
/// - LOW auth headers from S3 credentials
/// - Manual redirect following with auth preservation (reqwest strips Authorization on redirect)
/// - SSRF guard: only follows redirects to *.archive.org or the configured host
/// - HTML error page stripping
/// - Optional resume via Range header. A 416 answering that header is
///   returned as a response, not an error, so the caller can read its
///   `Content-Range` (see [`range_not_satisfiable`]); without a Range
///   header a 416 is an [`IaError::Http`] like any other failure status
/// - View-counter suppression via `cnt=0` (see `count_views`)
///
/// When `count_views` is `false` (the default for every internal caller) the
/// URL is rewritten through [`ensure_cnt_zero`] to suppress archive.org's
/// public view counter. Set `count_views = true` to leave the URL untouched —
/// archive.org only counts a view when the `cnt` parameter is absent
/// entirely.
///
/// Returns the raw response for callers to consume (stream to disk or collect to bytes).
pub(crate) async fn fetch_response(
    client: &IaClient,
    url: &str,
    resume_from: Option<u64>,
    count_views: bool,
) -> Result<reqwest::Response> {
    fetch_response_via(
        client.no_redirect_http(),
        client,
        url,
        resume_from.map(ByteRange::From),
        count_views,
        None,
        None,
    )
    .await
    .map(|(response, _slot)| response)
}

/// A download's slot on the server its response came from (see
/// [`ServerSlots`]), held for as long as the response or its body is read.
pub(crate) type Slot = Option<slots::SlotGuard>;

/// [`fetch_response`] over the transport `http` (which must not follow
/// redirects), with any [`ByteRange`]. A 416 answering a `range` is
/// returned as a response, as in [`fetch_response`].
///
/// With `slots`, every hop first waits for a slot on its server (the URL's
/// authority). A redirect gives its slot back before the next hop takes
/// one, so the request never holds two and never waits while holding one;
/// the slot of the hop that answered is returned with the response, and the
/// caller keeps it until the response is dropped. Without `slots`, the slot
/// is `None`.
pub(crate) async fn fetch_response_via(
    http: &reqwest::Client,
    client: &IaClient,
    url: &str,
    range: Option<ByteRange>,
    count_views: bool,
    download: Option<&DownloadOpts>,
    mut starting: Option<slots::Starting>,
) -> Result<(reqwest::Response, Slot)> {
    // Build auth header if credentials are available.
    let auth_value = client
        .config()
        .s3_access
        .as_deref()
        .zip(client.config().s3_secret.as_deref())
        .map(|(access, secret)| format!("LOW {access}:{secret}"));

    // Use the no-redirect client and follow redirects manually so the
    // Authorization header is preserved. archive.org redirects /download/
    // to data-node hosts (ia800XXX.us.archive.org), and reqwest strips
    // Authorization on redirect by default.
    //
    // Inject `cnt=0` on the initial URL (unless the caller opted in to view
    // counting) so archive.org does not count the request against the
    // public view counter. Redirected URLs from data nodes are not modified
    // (the view counter lives on archive.org).
    let max_redirects = 10;
    let mut current_url = if count_views {
        url.to_string()
    } else {
        ensure_cnt_zero(url)
    };
    let mut resp = None;

    for _ in 0..=max_redirects {
        let server = server_of(&current_url);
        let slot = match download {
            Some(opts) => {
                let key = opts
                    .datanodes
                    .as_deref()
                    .and_then(|pair| pair.key_for(&server))
                    .unwrap_or(&server);
                opts.server_slots.acquire_on(key, &server).await
            }
            None => None,
        };
        let mut slot = slot;
        // No request, and no redirect hop, after the run was stopped (see
        // `DownloadOpts::stop`), however long the slot took.
        if download.is_some_and(|opts| opts.stop.stopped().is_some()) {
            return Err(IaError::Interrupted);
        }
        // The file's first request, while it holds this slot, is no longer
        // a file to come on this server (see `ServerSlots::room`).
        if let (Some(held), Some(s)) = (slot.as_mut(), starting.take()) {
            held.carry(s);
        }
        let request = |http: &reqwest::Client| {
            let mut req = http.get(&current_url);
            if let Some(ref auth) = auth_value {
                req = req.header("Authorization", auth);
            }
            if let Some(range) = range {
                req = req.header("Range", range.header_value());
            }
            req
        };

        // Recorded here, per hop, because these transports bypass the
        // client's middleware (see `retry::send_recorded`).
        let r = match slot.as_mut() {
            // The slot's own client, which reuses the slot's connection
            // (see `slots::Seat`). hyper skips the resolver, and so the
            // slot's one-connection gate, for a host given as an IP
            // address; those take the path below.
            Some(guard) if !host_is_address(&current_url) => {
                send_on_slot(client, guard, &server, &request).await?
            }
            _ => {
                // A slot taken idle from a named host keeps no socket
                // beside this request's own.
                if let Some(guard) = slot.as_mut() {
                    guard.drop_client().await;
                }
                let mut req = request(http);
                if download.is_some() {
                    // A download's connection lives only as long as its
                    // slot: it is closed when the response ends, so the
                    // sockets open to a server never outnumber the slots
                    // held there (see `IaClient::range_http`).
                    req = req.header("Connection", "close");
                }
                crate::retry::send_recorded(client.retry_stats(), req)
                    .await
                    .map_err(|e| IaError::Network(reqwest_middleware::Error::Reqwest(e)))?
            }
        };

        if r.status().is_redirection() {
            let location = r
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| IaError::Http {
                    status: r.status().as_u16(),
                    message: "redirect without Location header".to_string(),
                    retry_after: None,
                })?;

            let base = reqwest::Url::parse(&current_url)
                .map_err(|e| IaError::Config(format!("invalid download URL: {e}")))?;
            let new_url = base
                .join(location)
                .map_err(|e| IaError::Config(format!("invalid redirect location: {e}")))?;

            // Only follow redirects to *.archive.org (SSRF guard).
            // Also allow the configured host so tests with wiremock work.
            let config_host = client.host();
            match new_url.host_str() {
                Some(host)
                    if host == "archive.org"
                        || host.ends_with(".archive.org")
                        || new_url.authority() == config_host
                        // This crate's own tests redirect between loopback
                        // servers on different ports, standing for an item's
                        // two datanodes, by address or as localhost. Never in
                        // a build that ships.
                        || (cfg!(test) && (host == "127.0.0.1" || host == "localhost")) =>
                {
                    debug!(location = %new_url, "following redirect");
                    current_url = new_url.to_string();
                    // This hop's answer and its slot go back before the
                    // next hop takes one.
                    drop(r);
                    starting = slot.as_mut().and_then(slots::SlotGuard::put_down);
                    drop(slot);
                    continue;
                }
                _ => {
                    return Err(IaError::Http {
                        status: r.status().as_u16(),
                        message: format!("redirect to non-archive.org domain: {new_url}"),
                        retry_after: None,
                    });
                }
            }
        }

        resp = Some((r, slot, server));
        break;
    }

    let (response, mut slot, server) = resp.ok_or_else(|| IaError::Http {
        status: 0,
        message: "too many redirects".to_string(),
        retry_after: None,
    })?;
    // Answered: the file is no longer about to start.
    drop(slot.as_mut().and_then(slots::SlotGuard::put_down));

    let status = response.status();
    // A 416 answers the Range header we sent: the resume offset is at or
    // past the end of the server's copy. Its Content-Range names the
    // server's length, which `download_file` needs, so it is returned to
    // the caller instead of being collapsed into `IaError::Http` here.
    // Callers that send no Range keep seeing a 416 as the plain HTTP error.
    let range_not_satisfiable =
        range.is_some() && status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE;
    if !status.is_success()
        && status != reqwest::StatusCode::PARTIAL_CONTENT
        && !range_not_satisfiable
    {
        // A 429 or 5xx lowers the server's connection budget (see
        // `ServerSlots::report`); the caller still retries as before.
        if let (Some(opts), Some(guard)) = (download, slot.as_ref()) {
            opts.server_slots.report(guard, &server, status.as_u16());
        }
        return Err(http_error_from(response).await);
    }

    Ok((response, slot))
}

/// How many times a request on a slot's client is sent again, 5 ms apart,
/// when the client asks for a second connection (see
/// [`slots::SecondConnection`]) before the slot replaces the client: about
/// the time hyper takes to put the previous response's connection back in
/// the pool.
const SECOND_CONNECTION_TRIES: u32 = 10;

/// Send `request` over the slot `guard`'s own client, to `server` (the
/// URL's authority). A refused second connection means the slot's
/// connection is not idle in its pool: not back yet (after a few tries it
/// is), or gone, and then the slot replaces its client. Nothing was sent on
/// a refusal, so it is not recorded as a request. A failed send, or an
/// answer with `Connection: close`, spends the slot's connection.
async fn send_on_slot(
    client: &IaClient,
    guard: &mut slots::SlotGuard,
    server: &str,
    request: &(dyn Fn(&reqwest::Client) -> reqwest::RequestBuilder + Sync),
) -> Result<reqwest::Response> {
    let mut refused = 0;
    loop {
        let http = guard.http(client, server).await?;
        let started = std::time::Instant::now();
        let sent = request(&http).send().await;
        drop(http);
        match sent {
            Err(e) if slots::is_second_connection(&e) => {
                refused += 1;
                if refused >= SECOND_CONNECTION_TRIES {
                    debug!(
                        server,
                        "the slot's connection is gone; replacing its client"
                    );
                    guard.spend();
                    refused = 0;
                } else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            Err(e) => {
                client
                    .retry_stats()
                    .record_exchange(started.elapsed(), None);
                guard.spend();
                return Err(IaError::Network(reqwest_middleware::Error::Reqwest(e)));
            }
            Ok(response) => {
                client
                    .retry_stats()
                    .record_exchange(started.elapsed(), Some(&response));
                let closes = response
                    .headers()
                    .get_all(reqwest::header::CONNECTION)
                    .iter()
                    .any(|v| {
                        v.to_str()
                            .is_ok_and(|v| v.to_ascii_lowercase().contains("close"))
                    });
                if closes {
                    guard.spend();
                }
                return Ok(response);
            }
        }
    }
}

/// Whether `url`'s host is an IP address (or the URL does not parse).
fn host_is_address(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .is_none_or(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok()
        })
}

/// The server a download URL goes to, for [`ServerSlots`]: its authority
/// (the host, and the port when the URL gives one), or the URL itself if it
/// does not parse.
fn server_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|url| url.authority().to_string())
        .unwrap_or_else(|_| url.to_string())
}

/// Turn a non-success response into [`IaError::Http`], consuming the body
/// for the message.
///
/// IA often returns full HTML error pages (e.g. "Item not available"); those
/// are replaced by the status's canonical reason phrase.
async fn http_error_from(response: reqwest::Response) -> IaError {
    let status = response.status();
    // Read before the body is consumed; the per-file retry loop honors it.
    let retry_after = crate::retry::extract_retry_after(response.headers());
    let body = response.text().await.unwrap_or_default();
    let message = if body.contains("<!DOCTYPE") || body.contains("<html") {
        status
            .canonical_reason()
            .unwrap_or("unknown error")
            .to_string()
    } else {
        body
    };
    IaError::Http {
        status: status.as_u16(),
        message,
        retry_after,
    }
}

/// Decide what a 416 on a resume `Range` request means for the `.part`.
///
/// The caller has already established that `response` is a 416 and that it
/// answered a request for `bytes={offset}-`, where `offset` is the length of
/// the `.part` file at `part_path`. The server is saying that offset is at
/// or past the end of its copy of the file, and its
/// `Content-Range: bytes */total` names that copy's length. Nothing more can
/// be streamed from this `.part`, so:
///
/// - `total` differs from the metadata size: [`IaError::ServerSizeMismatch`].
///   The two disagree and retrying cannot reconcile them. The `.part` is
///   left alone, as [`check_content_range`] leaves it on a 206.
/// - `total`, the metadata size, and `offset` all agree: the `.part` is the
///   whole file. `Ok(())` is returned and the caller finishes it in place
///   (md5 compare when the file is verified, then the rename) instead of
///   downloading it again.
/// - `total` equals the metadata size but the `.part` is longer, or the size
///   is unknown or exempt (see [`is_size_unknowable`]) so there is no third
///   party to agree: the `.part` is removed and the retryable
///   [`IaError::ResumeFailed`] is returned, its reason naming the 416, both
///   lengths and why the `.part` could not be resumed; the next attempt,
///   if there is one, starts from byte 0. (Not `DownloadSizeMismatch`:
///   nothing was received, and with equal lengths that message would read
///   as a contradiction.)
/// - no parseable total: the plain [`IaError::Http`] a 416 always was.
///
/// The caller must close any writer on `part_path` before calling this.
async fn range_not_satisfiable(
    response: reqwest::Response,
    identifier: &str,
    file: &FileMetadata,
    offset: u64,
    part_path: &Path,
) -> Result<()> {
    debug_assert_eq!(
        response.status(),
        reqwest::StatusCode::RANGE_NOT_SATISFIABLE
    );
    let server_size = response
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range_total);
    let Some(server_size) = server_size else {
        return Err(http_error_from(response).await);
    };
    let metadata_size = file
        .size
        .filter(|_| !is_size_unknowable(identifier, &file.name));
    match metadata_size {
        Some(metadata_size) if metadata_size != server_size => {
            warn!(
                file = %file.name,
                metadata_size,
                server_size,
                offset,
                "416 on resume: server length differs from item metadata; keeping .part"
            );
            Err(IaError::ServerSizeMismatch {
                file: file.name.clone(),
                metadata_size,
                server_size,
            })
        }
        Some(metadata_size) if metadata_size == offset => {
            info!(
                file = %file.name,
                size = offset,
                "416 on resume: .part already holds the whole file; finishing it in place"
            );
            Ok(())
        }
        _ => {
            warn!(
                file = %file.name,
                server_size,
                offset,
                "416 on resume: .part is already at or past the file's length; deleting it"
            );
            // Facts only: the retry loop decides whether there is a next
            // attempt, and this text is the file's failure when there is not.
            let why = if offset > server_size {
                "the .part file is longer than the file"
            } else if offset == server_size {
                "the .part file is as long as the file but the item metadata has no size \
                 that can confirm it"
            } else {
                "the server refused to resume it although it is shorter than the file"
            };
            let removal = match fs::remove_file(part_path).await {
                Ok(()) => "so the .part file was removed".to_string(),
                Err(e) => format!("and removing the .part file failed: {e}"),
            };
            let reason = format!(
                "the server answered 416 to a resume from byte {offset} of its \
                 {server_size}-byte copy; {why}, {removal}"
            );
            Err(IaError::ResumeFailed {
                file: file.name.clone(),
                reason,
            })
        }
    }
}

/// The `Last-Modified` header of `response` as a timestamp, if it has one
/// that parses.
fn last_modified_of(response: &reqwest::Response) -> Option<std::time::SystemTime> {
    response
        .headers()
        .get("last-modified")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| httpdate::parse_http_date(s).ok())
}

/// Feed the first `resumed_bytes` of the `.part` at `part_path` into a fresh
/// md5 state, so a hash that continues over the rest of the stream (or over
/// nothing, when the `.part` is already the whole file) covers exactly the
/// bytes the caller counts. Anything past `resumed_bytes` is not read, so
/// the hash matches the length the caller reports even if the file grew
/// after it was measured.
///
/// Reading the `.part` can take tens of seconds on a 10 GB partial, so a
/// `Verifying` progress event goes out first and again every 16 MiB.
async fn seed_hasher_from_part(
    identifier: &str,
    file: &FileMetadata,
    part_path: &Path,
    resumed_bytes: u64,
    progress: Option<&(dyn Fn(DownloadProgress) + Send + Sync)>,
) -> Result<md5::Md5> {
    use md5::{Digest, Md5};
    use tokio::io::AsyncReadExt;

    let mut h = Md5::new();
    if let Some(p) = progress {
        p(DownloadProgress {
            identifier: identifier.to_string(),
            file_name: file.name.clone(),
            bytes_downloaded: 0,
            total_bytes: Some(resumed_bytes),
            status: DownloadStatus::Verifying,
        });
    }
    let mut seed = fs::File::open(part_path).await?.take(resumed_bytes);
    let mut buf = vec![0u8; 1024 * 1024];
    let mut seeded: u64 = 0;
    let mut last_emit: u64 = 0;
    loop {
        let n = seed.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        seeded += n as u64;
        if let Some(p) = progress {
            if seeded - last_emit >= 16 * 1024 * 1024 {
                p(DownloadProgress {
                    identifier: identifier.to_string(),
                    file_name: file.name.clone(),
                    bytes_downloaded: seeded,
                    total_bytes: Some(resumed_bytes),
                    status: DownloadStatus::Verifying,
                });
                last_emit = seeded;
            }
        }
    }
    Ok(h)
}

/// Where a download that failed its md5 check is kept: beside the file, as
/// `<name>.md5-mismatch`. Nothing resumes from or skips on this name. An
/// item file literally named `<name>.md5-mismatch` would share the path,
/// as one named `<name>.part` shares the partial file's; an item download
/// refuses `<name>` in both cases (see [`working_path_collisions`]).
fn mismatch_path(file_path: &Path) -> PathBuf {
    with_suffix(file_path, ".md5-mismatch")
}

/// Where a download keeps its bytes until they are finished: beside the
/// file, as `<name>.part`.
fn part_path(file_path: &Path) -> PathBuf {
    with_suffix(file_path, ".part")
}

/// `path` with `suffix` appended to its last component, byte for byte: a
/// path that is not UTF-8 keeps its bytes (#286), and a UTF-8 path gives
/// what `format!("{}{suffix}", path.display())` gave before, so working
/// files left by earlier versions are still found.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Turn a `.part` whose byte count already matches the item metadata into
/// the finished file: compare the md5 when `hasher` is present (keeping the
/// bytes as `<name>.md5-mismatch` on a mismatch, see [`mismatch_path`]),
/// rename it into place, remove an earlier `.md5-mismatch` once the file is
/// verified, set its mtime, and report completion.
///
/// Shared by the normal end of a stream and by the 416 shortcut in
/// [`range_not_satisfiable`], so both finish a file the same way.
#[allow(clippy::too_many_arguments)]
async fn finish_part(
    identifier: &str,
    file: &FileMetadata,
    file_path: &Path,
    part_path: &Path,
    bytes_downloaded: u64,
    hasher: Option<md5::Md5>,
    last_modified: Option<std::time::SystemTime>,
    opts: &DownloadOpts,
    progress: Option<&(dyn Fn(DownloadProgress) + Send + Sync)>,
    start: std::time::Instant,
) -> Result<FileDownloadResult> {
    // Post-download checksum comparison using the inline-computed hash.
    let hasher_matched = hasher.is_some() && file.md5.is_some();
    if let Some(hasher) = hasher {
        if let Some(expected_md5) = &file.md5 {
            if let Some(p) = progress {
                p(DownloadProgress {
                    identifier: identifier.to_string(),
                    file_name: file.name.clone(),
                    bytes_downloaded,
                    total_bytes: file.size,
                    status: DownloadStatus::Verifying,
                });
            }

            use md5::Digest;
            let actual_md5 = crate::upload::checksum::to_hex(&hasher.finalize());
            if &actual_md5 != expected_md5 {
                // Keep the bytes under a name nothing resumes from, so the
                // copy can be compared against the source or a second
                // download. The rename replaces an earlier bad copy, or a
                // planted symlink at that path, without following it. If
                // it cannot (a directory in the way, say), the .part must
                // still go: left in place, every later run would re-hash
                // the same bytes and fail the same way.
                let kept_path = mismatch_path(file_path);
                let kept = match fs::rename(part_path, &kept_path).await {
                    Ok(()) => {
                        warn!(
                            file = %file.name,
                            expected = %expected_md5,
                            actual = %actual_md5,
                            kept = %kept_path.display(),
                            "md5 mismatch; keeping the download for inspection"
                        );
                        Some(kept_path.display().to_string())
                    }
                    Err(e) => {
                        warn!(
                            file = %file.name,
                            expected = %expected_md5,
                            actual = %actual_md5,
                            kept = %kept_path.display(),
                            error = %e,
                            "md5 mismatch; could not keep the download, removing it"
                        );
                        let _ = fs::remove_file(part_path).await;
                        None
                    }
                };
                return Err(IaError::ChecksumMismatch {
                    file: file.name.clone(),
                    expected: expected_md5.clone(),
                    actual: actual_md5,
                    kept,
                });
            }
        }
    }

    // Finalize: rename .part to final name
    fs::rename(part_path, file_path).await?;

    // Verified and in place. An earlier bad copy has told its story, so it
    // goes; if it cannot be removed, that is a stale file to mention, not a
    // failure of a download that already succeeded.
    if hasher_matched {
        let kept_path = mismatch_path(file_path);
        if fs::symlink_metadata(&kept_path).await.is_ok() {
            match fs::remove_file(&kept_path).await {
                Ok(()) => info!(
                    file = %file.name,
                    kept = %kept_path.display(),
                    "removed the earlier md5-mismatch copy"
                ),
                Err(e) => warn!(
                    file = %file.name,
                    kept = %kept_path.display(),
                    error = %e,
                    "could not remove the earlier md5-mismatch copy"
                ),
            }
        }
    }

    // Set mtime from Last-Modified header
    if !opts.no_timestamps {
        if let Some(mtime) =
            last_modified.or_else(|| file.mtime.map(|t| UNIX_EPOCH + Duration::from_secs(t)))
        {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .open(file_path)
                .and_then(|f| f.set_modified(mtime));
        }
    }

    info!(file = %file.name, bytes = bytes_downloaded, "download complete");

    if let Some(p) = progress {
        p(DownloadProgress {
            identifier: identifier.to_string(),
            file_name: file.name.clone(),
            bytes_downloaded,
            total_bytes: file.size,
            status: DownloadStatus::Complete,
        });
    }

    Ok(FileDownloadResult {
        file_name: file.name.clone(),
        bytes: bytes_downloaded,
        status: DownloadStatus::Complete,
        elapsed: start.elapsed(),
    })
}

/// Download a single file from an item.
pub async fn download_file(
    client: &IaClient,
    identifier: &str,
    file: &FileMetadata,
    dest_dir: &Path,
    opts: &DownloadOpts,
    progress: Option<&(dyn Fn(DownloadProgress) + Send + Sync)>,
) -> Result<FileDownloadResult> {
    let start = std::time::Instant::now();
    let file_path = validate_download_path(dest_dir, &file.name)?;

    // Check for symlinks in the destination path before creating directories.
    // A symlink in the path could redirect writes outside dest_dir.
    if let Some(parent) = file_path.parent() {
        if let Ok(relative) = parent.strip_prefix(dest_dir) {
            let mut check = dest_dir.to_path_buf();
            for component in relative.components() {
                check.push(component);
                // Use symlink_metadata to detect symlinks without following them
                if let Ok(meta) = fs::symlink_metadata(&check).await {
                    if meta.file_type().is_symlink() {
                        return Err(IaError::PathTraversal {
                            path: check.display().to_string(),
                            dest_dir: dest_dir.display().to_string(),
                        });
                    }
                }
            }
        }

        fs::create_dir_all(parent).await?;
    }

    // Skip check: existing file with matching size + mtime
    if !opts.checksum {
        if let Some(skip_reason) = should_skip(&file_path, file).await {
            debug!(file = %file.name, reason = %skip_reason, "skipping file");
            if let Some(p) = progress {
                p(DownloadProgress {
                    identifier: identifier.to_string(),
                    file_name: file.name.clone(),
                    bytes_downloaded: 0,
                    total_bytes: file.size,
                    status: DownloadStatus::Skipped(skip_reason.clone()),
                });
            }
            return Ok(FileDownloadResult {
                file_name: file.name.clone(),
                bytes: 0,
                status: DownloadStatus::Skipped(skip_reason),
                elapsed: start.elapsed(),
            });
        }
    }

    // Checksum skip: compute local MD5 and compare.
    //
    // The hash can take several seconds for large files. Emit a Verifying
    // progress event first so UIs can show activity instead of sitting
    // silent while disk I/O grinds.
    if opts.checksum && file_path.exists() && file.md5.is_some() {
        if let Some(p) = progress {
            p(DownloadProgress {
                identifier: identifier.to_string(),
                file_name: file.name.clone(),
                bytes_downloaded: 0,
                total_bytes: file.size,
                status: DownloadStatus::Verifying,
            });
        }
    }

    if opts.checksum {
        if let Some(skip_reason) = should_skip_checksum(&file_path, file).await {
            debug!(file = %file.name, reason = %skip_reason, "skipping file (checksum match)");
            if let Some(p) = progress {
                p(DownloadProgress {
                    identifier: identifier.to_string(),
                    file_name: file.name.clone(),
                    bytes_downloaded: 0,
                    total_bytes: file.size,
                    status: DownloadStatus::Skipped(skip_reason.clone()),
                });
            }
            return Ok(FileDownloadResult {
                file_name: file.name.clone(),
                bytes: 0,
                status: DownloadStatus::Skipped(skip_reason),
                elapsed: start.elapsed(),
            });
        }
    }

    // After the skip checks, so a file already complete on disk is skipped
    // as before; before anything is read from or written to its working
    // paths (#270).
    let refusal = match &opts.working_path_check {
        Some(check) => check
            .refusal
            .get_or_init(|| working_path_refusal(&file_path, file, &check.taken))
            .await
            .clone(),
        None => None,
    };
    if let Some(message) = refusal {
        let status = DownloadStatus::Failed(message);
        if let Some(p) = progress {
            p(DownloadProgress {
                identifier: identifier.to_string(),
                file_name: file.name.clone(),
                bytes_downloaded: 0,
                total_bytes: file.size,
                status: status.clone(),
            });
        }
        return Ok(FileDownloadResult {
            file_name: file.name.clone(),
            bytes: 0,
            status,
            elapsed: start.elapsed(),
        });
    }

    if opts.dry_run {
        return Ok(FileDownloadResult {
            file_name: file.name.clone(),
            bytes: file.size.unwrap_or(0),
            status: DownloadStatus::Skipped("dry run".to_string()),
            elapsed: start.elapsed(),
        });
    }

    // Download URL
    let encoded_name = urlencoding::encode(&file.name);
    let url = client.url(&format!("/download/{identifier}/{encoded_name}"));
    let part_path = part_path(&file_path);

    // Whether this download's requests may count a view (see
    // `DownloadOpts::count_views`).
    let mut count_views = opts.count_views;

    // The file holds no slot yet; until its first request is answered, a
    // large file starting now leaves it room before it splits.
    let mut starting = Some(opts.server_slots.starting());

    // A large file in a run of one file goes over parallel ranges (#16)
    // unless the server does not answer the first range request with the
    // range it asked for. Any other file goes whole, on one stream; a part
    // journal left by an earlier split run is settled below.
    if parallel::applies(opts, identifier, file) {
        match parallel::download(
            client,
            identifier,
            file,
            &file_path,
            &part_path,
            &url,
            opts,
            progress,
            start,
            starting.take(),
        )
        .await?
        {
            parallel::Outcome::Done(result) => return Ok(result),
            parallel::Outcome::Unsupported => {
                debug!(
                    file = %file.name,
                    "no 206 for the range asked for; downloading on one stream"
                );
                // That request already counted the view, if one was to be
                // counted.
                count_views = false;
            }
            parallel::Outcome::JournalPathTaken => {}
        }
    }

    // Check for partial file (.part) for resume.
    //
    // A symlink .part goes first (#25). File::open follows links, so a
    // planted link would otherwise lend its target's length to the Range
    // request; the 206 tail would then land at offset 0 of a fresh .part,
    // and a later run could resume that tail into a wrong file of the
    // right length. Remove the link now, so no Range is ever shaped by it.
    if let Ok(meta) = fs::symlink_metadata(&part_path).await {
        if meta.file_type().is_symlink() {
            warn!(file = %file.name, "removing symlink .part file before resume");
            fs::remove_file(&part_path).await?;
        }
    }
    // A part journal beside the .part (#16) means the .part may have holes
    // and its length is not a resume offset. Cut it back to the bytes on
    // disk from byte 0, or discard it, before the length is read.
    parallel::settle_for_single_stream(file, &part_path).await?;
    // Open first, then stat the fd, so the length is of the file actually
    // opened and a directory or other non-regular file is never resumed.
    // (The fd metadata cannot tell a link planted after the check above;
    // the two later symlink checks keep every write off such a link.)
    let resume_from = match fs::File::open(&part_path).await {
        Ok(f) => {
            let meta = f.metadata().await?;
            if !meta.is_file() {
                warn!(file = %file.name, "skipping resume: .part path is not a regular file");
                None
            } else {
                Some(meta.len())
            }
        }
        Err(_) => None,
    };

    if let Some(p) = progress {
        p(DownloadProgress {
            identifier: identifier.to_string(),
            file_name: file.name.clone(),
            bytes_downloaded: resume_from.unwrap_or(0),
            total_bytes: file.size,
            status: DownloadStatus::Starting,
        });
    }

    // Every request of the download holds a slot on its server (see
    // `DownloadOpts::server_slots`) for as long as its response is read.
    let first = fetch_response_via(
        client.range_http(),
        client,
        &url,
        resume_from.map(ByteRange::From),
        count_views,
        Some(opts),
        // Carried with the request's slot until it is answered.
        starting.take(),
    )
    .await;
    let (response, mut slot) = first?;
    // Only the first request may count a view: every re-request below (after
    // a body error, a stall or a shed) sends `cnt=0`, as range streams do.
    count_views = false;
    // A 416 only comes back when a Range header was sent, so the resume
    // offset is always present alongside it.
    if let (Some(offset), reqwest::StatusCode::RANGE_NOT_SATISFIABLE) =
        (resume_from, response.status())
    {
        let last_modified = last_modified_of(&response);
        range_not_satisfiable(response, identifier, file, offset, &part_path).await?;
        // The response is consumed: no connection is open any more, so the
        // slot goes back before the .part is hashed from disk.
        drop(slot);
        // The .part is the whole file, but never finish it through a
        // symlink: renaming the link into place would leave a Complete
        // download pointing outside dest_dir and the mtime write would go
        // through it. The check before the resume offset was read removes
        // a link that was already there; this guards against one planted
        // since. Remove it and restart from byte 0, as the symlink check
        // on the streaming path does.
        if let Ok(meta) = fs::symlink_metadata(&part_path).await {
            if meta.file_type().is_symlink() {
                warn!(file = %file.name, "removing symlink .part file");
                fs::remove_file(&part_path).await?;
                return Err(IaError::ResumeFailed {
                    file: file.name.clone(),
                    reason: ".part path is a symlink".to_string(),
                });
            }
        }
        // Hash the .part from disk when the file is verified, then finish
        // it without streaming anything.
        let hasher = if verifies(opts, identifier, file) {
            Some(seed_hasher_from_part(identifier, file, &part_path, offset, progress).await?)
        } else {
            None
        };
        return finish_part(
            identifier,
            file,
            &file_path,
            &part_path,
            offset,
            hasher,
            last_modified,
            opts,
            progress,
            start,
        )
        .await;
    }
    check_content_range(&response, identifier, file)?;
    if let Some(offset) = resume_from {
        check_range_start(&response, file, offset)?;
    }
    let status = response.status();

    // If we asked for a Range but got 200 (not 206), the server ignored our
    // Range header and is sending the full file.  Truncate the .part file so
    // we don't corrupt it by appending the full content after existing bytes.
    let mut resume_from = if resume_from.is_some() && status == reqwest::StatusCode::OK {
        debug!(file = %file.name, "server returned 200 for Range request, restarting download");
        // Will create/truncate below
        None
    } else {
        resume_from
    };

    // Parse Last-Modified for mtime
    let last_modified = last_modified_of(&response);

    // If .part is a symlink, remove it before writing. The check before
    // the resume offset was read handles a link that was already there;
    // this one guards against a link planted since, so no write ever goes
    // through a symlink.
    if let Ok(meta) = fs::symlink_metadata(&part_path).await {
        if meta.file_type().is_symlink() {
            warn!(file = %file.name, "removing symlink .part file");
            fs::remove_file(&part_path).await?;
            // Reset resume so we create a fresh file instead of trying to
            // append to the now-deleted path (which would fail with NotFound
            // if the server returned 206).
            resume_from = None;
        }
    }

    // Stream to .part file. Hyper delivers ~16 KB chunks; buffering coalesces
    // them into 256 KB writes to avoid per-chunk spawn_blocking round trips.
    let raw_file = if resume_from.is_some() {
        fs::OpenOptions::new().append(true).open(&part_path).await?
    } else {
        fs::File::create(&part_path).await?
    };
    let mut output = tokio::io::BufWriter::with_capacity(256 * 1024, raw_file);

    // Rolling MD5 hasher fed from the download stream — avoids the old
    // write-then-re-read-the-whole-file second pass. For resumed downloads,
    // seed it with the bytes already present in .part so the final hash
    // covers the full file.
    let mut hasher = if verifies(opts, identifier, file) {
        Some(match resume_from {
            // Seeding reads the full .part before the HTTP stream opens.
            Some(resumed_bytes) => {
                seed_hasher_from_part(identifier, file, &part_path, resumed_bytes, progress).await?
            }
            None => {
                use md5::Digest;
                md5::Md5::new()
            }
        })
    } else {
        None
    };

    let mut bytes_downloaded = resume_from.unwrap_or(0);
    let mut last_progress_at = bytes_downloaded;

    // Stream-level retry budget. `reqwest-retry` only sees the initial
    // response status; once we start reading the body it's on us (see
    // MAX_STREAM_RETRIES).
    let mut stream_attempt: usize = 0;
    // Stall budget, separate from the stream-error budget and capped at
    // `opts.retries` (#11). A stall is not a failure of the connection but
    // of its pace: the server is answering, too slowly to be worth waiting
    // for. Each stall re-requests with Range exactly as a stream error
    // does; when the budget is spent the file fails for good.
    let mut stall_attempt: usize = 0;
    let (stall_window, stall_grace) = stall::policy();
    let mut response = response;

    /// Why the chunk loop stopped reading a response body.
    enum StreamEnd {
        /// The body ended on its own.
        Done,
        /// The body stream returned an error.
        Error(reqwest_middleware::Error),
        /// The stall detector judged the stream too slow.
        Stalled { observed: u64, window_secs: u64 },
        /// The server's budget fell below the connections in use, and the
        /// range streams of split files have had their turn to stop (see
        /// `SlotGuard::take_whole_file_shed`).
        Shed,
    }

    loop {
        // Only a connection the server would resume with Range can be
        // given back under a drop and picked up again; one that ignores
        // Range runs to its end.
        let sheddable = response.status() == reqwest::StatusCode::PARTIAL_CONTENT
            || response
                .headers()
                .get(reqwest::header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
        let mut stream = response.bytes_stream();
        // Every stream is judged on its own clock: a re-request is a new
        // connection, possibly to a different backend, and gets the full
        // grace before its pace counts.
        let mut detector = (opts.min_speed > 0).then(|| {
            stall::StallDetector::new(
                opts.min_speed,
                stall_window,
                stall_grace,
                tokio::time::Instant::now(),
            )
        });
        // The check must run even when no chunk arrives, or a stream that
        // sends nothing would never be judged until the transport's read
        // timeout. `stream.next()` is cancel-safe, so a tick that wins the
        // race drops no bytes.
        let mut ticker = tokio::time::interval(stall::CHECK_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let end = loop {
            tokio::select! {
                next = stream.next() => match next {
                    Some(Ok(chunk)) => {
                        output.write_all(&chunk).await?;
                        if let Some(h) = hasher.as_mut() {
                            use md5::Digest;
                            h.update(&chunk);
                        }
                        bytes_downloaded += chunk.len() as u64;
                        if let Some(d) = detector.as_mut() {
                            d.record(tokio::time::Instant::now(), chunk.len() as u64);
                        }

                        // Early exit for a grossly oversized body (10% over,
                        // min 1 KB) so a runaway response cannot fill the
                        // disk. Any smaller discrepancy is caught by the
                        // exact count check after the stream ends.
                        // `{identifier}_files.xml` is exempt, as it is
                        // from that check (see `is_size_unknowable`).
                        if let Some(expected) = file
                            .size
                            .filter(|_| !is_size_unknowable(identifier, &file.name))
                        {
                            let max_allowed = expected + (expected / 10).max(1024);
                            if bytes_downloaded > max_allowed {
                                drop(output);
                                let _ = fs::remove_file(&part_path).await;
                                return Err(IaError::DownloadTooLarge {
                                    file: file.name.clone(),
                                    expected,
                                    received: bytes_downloaded,
                                });
                            }
                        }

                        // Rate-limit progress updates to every 256KB to
                        // reduce lock contention
                        if let Some(p) = progress {
                            if bytes_downloaded - last_progress_at >= 256 * 1024 {
                                p(DownloadProgress {
                                    identifier: identifier.to_string(),
                                    file_name: file.name.clone(),
                                    bytes_downloaded,
                                    total_bytes: file.size,
                                    status: DownloadStatus::Downloading,
                                });
                                last_progress_at = bytes_downloaded;
                            }
                        }
                    }
                    Some(Err(stream_err)) => {
                        break StreamEnd::Error(reqwest_middleware::Error::from(stream_err));
                    }
                    None => break StreamEnd::Done,
                },
                _ = ticker.tick() => {
                    if let Some(d) = detector.as_mut() {
                        if let Some(observed) = d.check(tokio::time::Instant::now()) {
                            break StreamEnd::Stalled {
                                observed,
                                window_secs: d.window_secs(),
                            };
                        }
                    }
                    if sheddable
                        && slot.as_ref().is_some_and(slots::SlotGuard::take_whole_file_shed)
                    {
                        break StreamEnd::Shed;
                    }
                }
            }
        };
        // Close the abandoned connection before opening the next one, and
        // give its slot back now: a body error waits before re-requesting,
        // and the server's slot must not sit idle through that wait. A
        // body left before its end takes its connection with it.
        if !matches!(end, StreamEnd::Done) {
            if let Some(guard) = slot.as_mut() {
                guard.spend();
            }
        }
        drop(stream);
        drop(slot.take());

        let shed = matches!(end, StreamEnd::Shed);
        match end {
            StreamEnd::Done => break,
            StreamEnd::Shed => {
                // Its slot is already given back (and forgotten, as the
                // budget is lower); the re-request below waits for one
                // under the new budget and resumes from the bytes on disk.
                // Not a failure: no budget is spent.
                output.flush().await?;
                debug!(
                    file = %file.name,
                    bytes_downloaded,
                    "server's connection budget fell; closing this connection and resuming later"
                );
            }
            StreamEnd::Error(m_err) => {
                // Any error after successful response headers is a
                // body-phase failure — connection drop, incomplete
                // message, decode error, or stream timeout. They all
                // share a remedy: sleep briefly, re-request with Range.
                // Flush buffered bytes to disk so the .part file size
                // matches `bytes_downloaded`: the Range offset for the
                // retry request, or what the next attempt resumes from.
                output.flush().await?;
                if stream_attempt >= MAX_STREAM_RETRIES {
                    return Err(IaError::Network(m_err));
                }
                stream_attempt += 1;
                let backoff = stream_retry_backoff(stream_attempt);
                warn!(
                    file = %file.name,
                    attempt = stream_attempt,
                    max = MAX_STREAM_RETRIES,
                    bytes_downloaded,
                    backoff_ms = backoff.as_millis() as u64,
                    error = %crate::error::format_error_chain(&m_err),
                    "body-stream error, retrying with Range",
                );
                tokio::time::sleep(backoff).await;
            }
            StreamEnd::Stalled {
                observed,
                window_secs,
            } => {
                // Flush first either way: the bytes that did arrive belong
                // on disk, as the Range offset or for a later resume.
                output.flush().await?;
                if stall_attempt >= opts.retries {
                    drop(output);
                    // This stall plus the ones already re-requested.
                    let stalls = stall_attempt + 1;
                    warn!(
                        file = %file.name,
                        stalls,
                        bytes_downloaded,
                        observed_bytes_per_sec = observed,
                        min_bytes_per_sec = opts.min_speed,
                        window_secs,
                        "stream below --min-speed and the stall budget is spent; keeping .part"
                    );
                    return Err(IaError::DownloadStalled {
                        file: file.name.clone(),
                        observed_bytes_per_sec: observed,
                        min_bytes_per_sec: opts.min_speed,
                        window_secs,
                        stalls,
                    });
                }
                stall_attempt += 1;
                // No backoff: the stream has already cost at least the
                // grace, and the server is answering, just too slowly.
                warn!(
                    file = %file.name,
                    attempt = stall_attempt,
                    max = opts.retries,
                    bytes_downloaded,
                    observed_bytes_per_sec = observed,
                    min_bytes_per_sec = opts.min_speed,
                    window_secs,
                    "stream below --min-speed, re-requesting with Range",
                );
            }
        }

        // Re-request from the bytes on disk. Shared by the stream-error,
        // stall and shed paths; a shed is not a retry, as for range streams.
        if !shed {
            client.retry_stats().record_retry();
        }
        let (new_resp, new_slot) = fetch_response_via(
            client.range_http(),
            client,
            &url,
            Some(ByteRange::From(bytes_downloaded)),
            count_views,
            Some(opts),
            None,
        )
        .await?;
        slot = new_slot;
        if new_resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            // Close the writer first: the mapping may remove .part.
            drop(output);
            let last_modified = last_modified_of(&new_resp).or(last_modified);
            range_not_satisfiable(new_resp, identifier, file, bytes_downloaded, &part_path).await?;
            drop(slot.take());
            // The .part is the whole file: the stream ended after its last
            // byte. The hasher already covers every byte written, so
            // finish in place.
            return finish_part(
                identifier,
                file,
                &file_path,
                &part_path,
                bytes_downloaded,
                hasher,
                last_modified,
                opts,
                progress,
                start,
            )
            .await;
        }
        check_content_range(&new_resp, identifier, file)?;
        if let Err(e) = check_range_start(&new_resp, file, bytes_downloaded) {
            // Nothing of this answer is written; the bytes already
            // received stay in the .part for the next attempt.
            output.flush().await?;
            return Err(e);
        }
        // If the server ignores Range and returns 200, the safe thing is
        // to surface an error rather than try to splice a full-file
        // stream onto an existing `.part` offset.
        if new_resp.status() == reqwest::StatusCode::OK && bytes_downloaded > 0 {
            return Err(IaError::ResumeFailed {
                file: file.name.clone(),
                reason: "server ignored Range header on retry".to_string(),
            });
        }
        response = new_resp;
    }

    output.flush().await?;
    drop(output);
    // The body has ended; the slot goes back before the checks and rename.
    drop(slot.take());

    // The stream ended. Refuse to rename a file whose byte count differs
    // from the item metadata. This runs before the md5 comparison because
    // that path moves .part away (to .md5-mismatch) on a mismatch.
    //
    // Short: the .part file is deliberately kept. The error is retryable
    // and the next attempt resumes it with Range.
    //
    // Long: the server sent more bytes than the metadata says the file has,
    // so the two disagree about its length and retrying cannot reconcile
    // them. A .part longer than the file is not a prefix of anything, and a
    // Range request from its end could only draw a 416, so it is removed.
    if let Some(expected) = file.size {
        if !is_size_unknowable(identifier, &file.name) {
            if bytes_downloaded > expected {
                warn!(
                    file = %file.name,
                    expected,
                    received = bytes_downloaded,
                    "body ran past the item metadata size; deleting .part"
                );
                let _ = fs::remove_file(&part_path).await;
                return Err(IaError::ServerSizeMismatch {
                    file: file.name.clone(),
                    metadata_size: expected,
                    server_size: bytes_downloaded,
                });
            }
            if bytes_downloaded < expected {
                warn!(
                    file = %file.name,
                    expected,
                    received = bytes_downloaded,
                    "byte count differs from item metadata; keeping .part for resume"
                );
                return Err(IaError::DownloadSizeMismatch {
                    file: file.name.clone(),
                    expected,
                    received: bytes_downloaded,
                });
            }
        }
    }

    finish_part(
        identifier,
        file,
        &file_path,
        &part_path,
        bytes_downloaded,
        hasher,
        last_modified,
        opts,
        progress,
        start,
    )
    .await
}

/// Check if a file should be skipped based on size + mtime.
async fn should_skip(path: &Path, file: &FileMetadata) -> Option<String> {
    let meta = fs::metadata(path).await.ok()?;
    let local_size = meta.len();

    // Size must match
    let remote_size = file.size?;
    if local_size != remote_size {
        return None;
    }

    // mtime must match
    let remote_mtime = file.mtime?;
    let local_mtime = meta.modified().ok()?;
    let local_ts = local_mtime
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if local_ts == remote_mtime {
        Some("size+mtime match".to_string())
    } else {
        None
    }
}

/// Check if a file should be skipped based on MD5 checksum.
async fn should_skip_checksum(path: &Path, file: &FileMetadata) -> Option<String> {
    if !path.exists() {
        return None;
    }
    let expected_md5 = file.md5.as_ref()?;
    let actual_md5 = compute_md5(path).await.ok()?;
    if &actual_md5 == expected_md5 {
        Some("checksum match".to_string())
    } else {
        None
    }
}

/// Compute MD5 hash of a file.
async fn compute_md5(path: &Path) -> Result<String> {
    use md5::{Digest, Md5};
    use tokio::io::AsyncReadExt;

    let mut file = fs::File::open(path).await?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 1024 * 1024]; // 1MB buffer

    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    Ok(crate::upload::checksum::to_hex(&hasher.finalize()))
}

/// Result of downloading an entire item.
#[derive(Debug)]
pub struct ItemDownloadResult {
    pub identifier: String,
    pub files_total: usize,
    pub files_downloaded: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    /// Files left unfinished because the run was stopped (see
    /// [`DownloadOpts::stop`]): never sent, or sent but not finished. They
    /// have no entry in `results`; their `.part` files are kept, so a later
    /// run resumes them.
    pub files_stopped: usize,
    pub bytes_total: u64,
    pub elapsed: Duration,
    pub results: Vec<FileDownloadResult>,
}

/// The text two file names share when they name one file on a
/// case-insensitive filesystem.
///
/// Empty and `.` path parts are dropped (`./Photo.txt` and `Dir//a.txt`
/// resolve to `Photo.txt` and `Dir/a.txt`), and each part is folded by
/// lowercasing, uppercasing and lowercasing again. A single lowercase
/// misses pairs that APFS and NTFS treat as one name, such as `ſ` (long s)
/// and `s`, `µ` (micro sign) and `μ`, or a word ending in capital sigma
/// and the same word with a medial `σ`; the round trip maps each pair to
/// one text. It also joins a few names those filesystems keep apart (`ß`
/// and `ss`); refusing one of those is the cost of comparing names rather
/// than probing the destination. Names that differ only in Unicode
/// normalization are not joined.
#[must_use]
fn collision_key(name: &str) -> String {
    name.split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .map(|part| part.to_lowercase().to_uppercase().to_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

/// For each file in `files`, the name of an earlier file whose name differs
/// from it only in letter case, if there is one.
///
/// Such names are one file on a case-insensitive filesystem (the default
/// on macOS and Windows): downloading both would replace the first with
/// the second while reporting both present. Names are compared, not the
/// destination probed, so every platform refuses the same files. The
/// whole path is compared through [`collision_key`], so a difference in a
/// directory name counts too. The first file in the item's order is the
/// one kept.
#[must_use]
fn case_only_collisions(files: &[crate::types::FileMetadata]) -> Vec<Option<String>> {
    use std::collections::hash_map::{Entry, HashMap};
    let mut first_by_key: HashMap<String, &str> = HashMap::new();
    files
        .iter()
        .map(|file| match first_by_key.entry(collision_key(&file.name)) {
            Entry::Occupied(kept) => Some((*kept.get()).to_string()),
            Entry::Vacant(slot) => {
                slot.insert(&file.name);
                None
            }
        })
        .collect()
}

/// The failure message for `file`, refused because its name differs from
/// `kept` only in letter case.
#[must_use]
fn case_collision_message(file: &str, kept: &str) -> String {
    format!(
        "{file} not downloaded: its name differs from {kept} only in letter case, \
         so both would be written to the same path on a case-insensitive filesystem"
    )
}

/// The suffixes of the paths beside `<name>` that the download of `<name>`
/// writes, renames or removes: the partial download ([`download_file`])
/// and the copy kept after a failed md5 check ([`mismatch_path`]).
/// `<name>.part.json` is not among them: a journal that does not parse is
/// never touched (see `parallel::Loaded::Foreign`).
const WORKING_PATH_SUFFIXES: [&str; 2] = [".part", ".md5-mismatch"];

/// Another file of the item whose name is one of a file's working paths:
/// `<name>` followed by one of [`WORKING_PATH_SUFFIXES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkingPathFile {
    /// The working path's suffix.
    suffix: &'static str,
    /// The other file's name, as the item lists it.
    other: String,
    /// Whether the other file is selected in this run.
    selected: bool,
    /// The other file's size in the item's metadata.
    size: Option<u64>,
    /// The other file's md5 in the item's metadata.
    md5: Option<String>,
}

/// The working-path check of one file: the other files at its working
/// paths, and the decision, made once so that the file's retries never
/// see what an earlier attempt left there.
#[derive(Debug, Default)]
pub(crate) struct WorkingPathCheck {
    taken: Vec<WorkingPathFile>,
    refusal: tokio::sync::OnceCell<Option<String>>,
}

/// For each file in `files`, the other files of the item that its working
/// paths would name (see [`WORKING_PATH_SUFFIXES`]), each marked as
/// selected when its name is in `selected`. Every listed file under a
/// name is returned, so names one key apart only in letter case are all
/// compared with what is on disk.
///
/// Names are compared through [`collision_key`], as for names that differ
/// only in letter case, so every platform finds the same pairs.
#[must_use]
fn working_path_collisions(
    files: &[crate::types::FileMetadata],
    selected: &[crate::types::FileMetadata],
) -> Vec<Vec<WorkingPathFile>> {
    use std::collections::{HashMap, HashSet};
    let mut by_key: HashMap<String, Vec<&crate::types::FileMetadata>> = HashMap::new();
    for file in files {
        by_key
            .entry(collision_key(&file.name))
            .or_default()
            .push(file);
    }
    let selected: HashSet<String> = selected.iter().map(|f| collision_key(&f.name)).collect();
    files
        .iter()
        .map(|file| {
            WORKING_PATH_SUFFIXES
                .iter()
                .flat_map(|suffix| {
                    let key = collision_key(&format!("{}{suffix}", file.name));
                    let selected = selected.contains(&key);
                    by_key
                        .get(&key)
                        .into_iter()
                        .flatten()
                        .map(move |other| WorkingPathFile {
                            suffix,
                            other: other.name.clone(),
                            selected,
                            size: other.size,
                            md5: other.md5.clone().filter(|md5| !md5.is_empty()),
                        })
                })
                .collect()
        })
        .collect()
}

/// Whether `file` is refused because one of its working paths may hold
/// another file of the item (`taken`, see [`WORKING_PATH_SUFFIXES`]), and
/// the message if so. Called once per file (see [`WorkingPathCheck`]), by
/// its first attempt that passes the skip checks and before anything is
/// written, so that its own retries never see what an attempt left there.
/// Refused when any of `taken` may be at its path.
///
/// - The other file is selected in this run: refused, whatever is on disk.
/// - Nothing is at the path, or something that is not a regular file (a
///   download never leaves one): not refused.
/// - A regular file is there. An earlier download of the item's
///   `<name>.part` would be at that path, and so would a partial download
///   of `<name>` (or its kept `.md5-mismatch` copy): only size and md5 tell
///   them apart. A size other than the listed one, or an md5 other than
///   the listed one, cannot be the other file: not refused, and the
///   download of `file` uses it as before. A size that matches with no
///   listed md5, or a matching md5, may be the other file: refused. So
///   does any regular file, when the other file is listed with neither
///   size nor md5.
async fn working_path_refusal(
    file_path: &Path,
    file: &FileMetadata,
    taken: &[WorkingPathFile],
) -> Option<String> {
    for taken in taken {
        let path = with_suffix(file_path, taken.suffix);
        let may_be_the_other = taken.selected
            || match fs::symlink_metadata(&path).await {
                Ok(meta) if meta.is_file() => {
                    if taken.size.is_some_and(|size| size != meta.len()) {
                        false
                    } else if let Some(listed) = &taken.md5 {
                        // An unreadable file is treated as the other file.
                        compute_md5(&path)
                            .await
                            .map_or(true, |md5| md5.eq_ignore_ascii_case(listed))
                    } else {
                        true
                    }
                }
                _ => false,
            };
        if may_be_the_other {
            debug!(
                file = %file.name,
                other = %taken.other,
                selected = taken.selected,
                "refused: a working path may hold an item file"
            );
            return Some(working_path_message(&file.name, &taken.other));
        }
    }
    None
}

/// The failure message for `file`, refused because the item has a file
/// named `other` at one of its working paths.
#[must_use]
fn working_path_message(file: &str, other: &str) -> String {
    format!(
        "{file} not downloaded: the item also has a file named {other}, the path the \
         download of {file} uses for its partial or mismatched data, so downloading {file} \
         could overwrite or remove {other}; to download {file}, download it on its own into \
         a --destdir that does not hold {other}"
    )
}

/// The `Retry-After` of `err` when it is a `429` (an [`IaError::Http`]
/// with status 429, or an [`IaError::RateLimited`]) asking for more than
/// the 429 rule's cap ([`crate::retry::RATE_LIMIT_MAX_WAIT`]): such a
/// request is not sent again, and the run stops (see
/// [`DownloadOpts::stop`]).
pub(crate) fn over_rate_limit_cap(err: &IaError) -> Option<u64> {
    let retry_after = match err {
        IaError::Http {
            status: 429,
            retry_after,
            ..
        } => (*retry_after)?,
        IaError::RateLimited { retry_after } => *retry_after,
        _ => return None,
    };
    crate::retry::is_over_rate_limit_cap(retry_after).then_some(retry_after)
}

/// The wait before a download request that failed with the retryable
/// `err` is sent again, retry number `n_past_retries + 1` on `backoff`:
/// the wait of the whole-file retries ([`with_retries`]) and of a range's
/// stream (`parallel::Budget`).
///
/// - A `429` ([`IaError::Http`] with status 429, or
///   [`IaError::RateLimited`]) follows the crate's 429 rule
///   ([`crate::retry::RateLimitRetry`]): a positive `Retry-After` is the
///   wait, at least 1 s; without one, or with `Retry-After: 0`, 1 s plus
///   the schedule's draw. A `Retry-After` over
///   [`crate::retry::RATE_LIMIT_MAX_WAIT`] is not waited out: `Err` holds
///   it, and the request is not sent again.
/// - Anything else: the server's `Retry-After` as given, otherwise the
///   schedule's draw ([`crate::retry::wait_before_retry`]).
///
/// The budget is the caller's: `--retries`, shared by a `429` and every
/// other retryable failure.
pub(crate) fn retry_wait(
    err: &IaError,
    backoff: &reqwest_retry::policies::ExponentialBackoff,
    n_past_retries: u32,
) -> std::result::Result<Duration, u64> {
    let rate_limited = matches!(
        err,
        IaError::Http { status: 429, .. } | IaError::RateLimited { .. }
    );
    if rate_limited {
        let retry_after = err.retry_after().unwrap_or(0);
        return crate::retry::rate_limit_wait(retry_after, backoff, n_past_retries)
            .ok_or(retry_after);
    }
    Ok(crate::retry::wait_before_retry(
        err.retry_after().map(Duration::from_secs),
        backoff,
        n_past_retries,
    ))
}

/// Run `attempt` until it succeeds, it fails with an error that is not
/// retryable, or `retries` resends are spent: the per-file retry of a
/// download (see `docs/usage.md`, "Retries"), shared by every download
/// request that is sent again as a whole, files and zip listings and
/// members alike.
///
/// Before each resend it waits [`retry_wait`]: after a `429`, the 429 rule
/// (at least 1 s; a `Retry-After` over 10 minutes ends the retries at once
/// with [`IaError::RateLimited`]); after anything else, the failed
/// response's `Retry-After` when it carried one, otherwise the standard
/// schedule's draw (random, up to a cap that doubles from 1 s to 60 s).
/// `on_error` sees every error first: [`ControlFlow::Break`] ends the
/// retries with the error it holds, [`ControlFlow::Continue`] hands it on
/// to the retryable check. `what` names the request in the log.
pub(crate) async fn with_retries<T, F, Fut>(
    client: &IaClient,
    what: &str,
    retries: usize,
    stop: Option<&crate::rate_limit::RateLimiter>,
    mut attempt: F,
    mut on_error: impl FnMut(IaError) -> ControlFlow<IaError, IaError>,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let backoff = crate::retry::backoff_policy(
        crate::retry::STANDARD_MIN_DELAY,
        crate::retry::STANDARD_MAX_DELAY,
        retries as u32,
    );
    let mut n_past_retries: usize = 0;
    loop {
        if stop.is_some_and(|stop| stop.stopped().is_some()) {
            debug!(file = %what, "not sent: the run was stopped");
            return Err(IaError::Interrupted);
        }
        let e = match attempt().await {
            Ok(value) => return Ok(value),
            Err(e) => match on_error(e) {
                ControlFlow::Break(e) => return Err(e),
                ControlFlow::Continue(e) => e,
            },
        };
        if !e.is_retryable() {
            debug!(file = %what, error = %e, "download failed (not retryable)");
            return Err(e);
        }
        // Before the budget: an over-cap 429 fails the same way however
        // many retries are left.
        if let Some(retry_after) = over_rate_limit_cap(&e) {
            warn!(file = %what, retry_after_s = retry_after, "download failed (429 asking to wait past the 429 rule's cap); stopping the run");
            if let Some(stop) = stop {
                stop.stop(retry_after);
            }
            return Err(IaError::RateLimited { retry_after });
        }
        if n_past_retries >= retries {
            warn!(file = %what, attempt = n_past_retries, error = %e, "download failed (retries spent)");
            return Err(e);
        }
        warn!(file = %what, attempt = n_past_retries, error = %e, "download failed (will retry)");
        let delay = match retry_wait(&e, &backoff, n_past_retries as u32) {
            Ok(delay) => delay,
            Err(retry_after) => return Err(IaError::RateLimited { retry_after }),
        };
        n_past_retries += 1;
        warn!(
            file = %what,
            attempt = n_past_retries,
            retry_after = e.retry_after().is_some(),
            "retrying after {:?}",
            delay
        );
        client.retry_stats().record_retry();
        match stop {
            Some(stop) => stop.sleep_unless_stopped(delay).await,
            None => tokio::time::sleep(delay).await,
        }
    }
}

/// Download all matching files from an item, using a shared semaphore for concurrency.
///
/// A file still waiting for a permit when the caller closes `semaphore` is
/// not downloaded and is reported as [`DownloadStatus::Failed`] under its
/// own name (see [`download_item_with_metadata`]).
pub async fn download_item(
    client: &IaClient,
    identifier: &str,
    opts: &DownloadOpts,
    semaphore: Arc<Semaphore>,
    progress: Option<Arc<dyn Fn(DownloadProgress) + Send + Sync>>,
) -> Result<ItemDownloadResult> {
    if let Some(ref p) = progress {
        p(DownloadProgress {
            identifier: identifier.to_string(),
            file_name: String::new(),
            bytes_downloaded: 0,
            total_bytes: None,
            status: DownloadStatus::Resolving,
        });
    }
    let item = read_item_metadata(client, identifier, &opts.stop).await?;
    download_item_with_metadata(client, identifier, &item, opts, semaphore, progress).await
}

/// Read `identifier`'s metadata for a download run stopped by `stop` (see
/// [`DownloadOpts::stop`]): a `429` is resent under the 429 rule
/// ([`crate::retry::RATE_LIMIT_RETRIES`] resends), its wait ends when the
/// run is stopped, and one whose `Retry-After` is over the cap stops the
/// run and is returned as [`IaError::RateLimited`]. When the run was
/// stopped before the read was (re)sent: [`IaError::Interrupted`]. For a
/// caller that reads an item's metadata itself before
/// [`download_item_with_metadata`].
pub async fn read_item_metadata(
    client: &IaClient,
    identifier: &str,
    stop: &crate::rate_limit::RateLimiter,
) -> Result<crate::types::ItemMetadata> {
    crate::rate_limit::retry_in_batch(
        stop,
        crate::retry::RateLimitRetry::new(crate::retry::RATE_LIMIT_RETRIES),
        || {
            crate::metadata::get_with_rate_limit(
                client,
                identifier,
                &[],
                crate::retry::RateLimitRetry::new(0),
            )
        },
        |_, _| {},
    )
    .await
    .unwrap_or(Err(IaError::Interrupted))
}

/// Download all matching files from an item using pre-fetched metadata.
///
/// Use this when you've already fetched the item's metadata (e.g. to compute
/// total size for disk pool assignment) and don't want a redundant API call.
///
/// Each file waits for a permit from `semaphore`. A file still waiting when
/// the caller closes the semaphore is not downloaded and is reported as
/// [`DownloadStatus::Failed`] under its own name.
pub async fn download_item_with_metadata(
    client: &IaClient,
    identifier: &str,
    item: &crate::types::ItemMetadata,
    opts: &DownloadOpts,
    semaphore: Arc<Semaphore>,
    progress: Option<Arc<dyn Fn(DownloadProgress) + Send + Sync>>,
) -> Result<ItemDownloadResult> {
    let start = std::time::Instant::now();

    // Filter files. Substitute `{identifier}` per-item so positional file-name
    // args like `'{identifier}.pdf'` work in batch/search/itemlist downloads.
    // Idempotent: literal names and already-substituted names pass through.
    let mut item_filter = opts.filter.clone();
    item_filter.names = crate::files::substitute_names(&opts.filter.names, identifier);
    let files = crate::files::list(item, &item_filter);
    let files_total = files.len();

    if files.is_empty() {
        return Ok(ItemDownloadResult {
            identifier: identifier.to_string(),
            files_total: 0,
            files_downloaded: 0,
            files_skipped: 0,
            files_failed: 0,
            files_stopped: 0,
            bytes_total: 0,
            elapsed: start.elapsed(),
            results: vec![],
        });
    }

    // Determine destination directory
    let dest_dir = if opts.no_directories {
        opts.destdir.clone()
    } else {
        opts.destdir.join(identifier)
    };

    // Clone file metadata for owned access in tasks
    let files_owned: Vec<crate::types::FileMetadata> = files.into_iter().cloned().collect();

    // Report total file count and bytes upfront so progress tracking has a stable denominator
    if let Some(ref p) = progress {
        let enumerated_bytes: u64 = files_owned.iter().filter_map(|f| f.size).sum();
        p(DownloadProgress {
            identifier: identifier.to_string(),
            file_name: String::new(),
            bytes_downloaded: 0,
            total_bytes: Some(enumerated_bytes),
            status: DownloadStatus::Enumerated {
                files_count: files_total,
                bytes_total: enumerated_bytes,
            },
        });
    }

    // Shared flag: set by any file task that hits disk-full so sibling tasks
    // abort early instead of hammering a full disk.
    let disk_full = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Names that differ only in case are one file on a case-insensitive
    // filesystem; every later one is refused before any request (#115).
    let collisions = case_only_collisions(&files_owned);
    // A file whose `.part` or `.md5-mismatch` path is another file of the
    // item may be refused once its skip checks have run (#270).
    let working_paths: std::collections::HashMap<String, Vec<WorkingPathFile>> = item
        .files
        .iter()
        .zip(working_path_collisions(&item.files, &files_owned))
        .filter(|(_, taken)| !taken.is_empty())
        .map(|(file, taken)| (file.name.clone(), taken))
        .collect();

    // Concurrent download with shared semaphore
    let mut handles = Vec::new();

    // Requests to either of the item's datanodes count against one budget.
    let mut item_opts = opts.for_item(item);
    // Only a run of one file splits a file into ranges (#16).
    if files_total != 1 {
        item_opts.one_file_run = false;
    }

    for (file, collides_with) in files_owned.into_iter().zip(collisions) {
        if let Some(kept) = collides_with {
            debug!(file = %file.name, kept = %kept, "refused: name differs only in case");
            let message = case_collision_message(&file.name, &kept);
            let status = DownloadStatus::Failed(message);
            if let Some(ref p) = progress {
                p(DownloadProgress {
                    identifier: identifier.to_string(),
                    file_name: file.name.clone(),
                    bytes_downloaded: 0,
                    total_bytes: file.size,
                    status: status.clone(),
                });
            }
            // A finished task keeps the results in the item's file order.
            handles.push((
                file.name.clone(),
                tokio::spawn(std::future::ready(Some(FileDownloadResult {
                    file_name: file.name,
                    bytes: 0,
                    status,
                    elapsed: start.elapsed(),
                }))),
            ));
            continue;
        }
        let client = client.clone();
        let identifier = identifier.to_string();
        let dest_dir = dest_dir.clone();
        let mut opts = item_opts.clone();
        if let Some(taken) = working_paths.get(&file.name) {
            opts.working_path_check = Some(Arc::new(WorkingPathCheck {
                taken: taken.clone(),
                ..Default::default()
            }));
        }
        let sem = Arc::clone(&semaphore);
        let progress = progress.clone();
        let disk_full = Arc::clone(&disk_full);
        let file_name = file.name.clone();

        let handle = tokio::spawn(async move {
            // `acquire` fails only when the caller closed the semaphore:
            // the file is not downloaded and is reported as failed.
            let permit = sem.acquire().await;
            let refusal = if permit.is_err() {
                Some("download stopped: the concurrency limit was closed")
            } else if disk_full.load(std::sync::atomic::Ordering::Relaxed) {
                // Another file already hit disk-full — skip immediately.
                Some("disk full (aborted)")
            } else {
                None
            };
            if let Some(refusal) = refusal {
                let status = DownloadStatus::Failed(refusal.to_string());
                if let Some(ref p) = progress {
                    p(DownloadProgress {
                        identifier: identifier.clone(),
                        file_name: file.name.clone(),
                        bytes_downloaded: 0,
                        total_bytes: file.size,
                        status: status.clone(),
                    });
                }
                return Some(FileDownloadResult {
                    file_name: file.name.clone(),
                    bytes: 0,
                    status,
                    elapsed: start.elapsed(),
                });
            }

            let prog_ref = progress.as_deref();
            // The wrong md5 the previous attempt produced, if it ended in a
            // checksum mismatch (#14). The same wrong md5 twice in a row
            // means the wire is fine and the source is wrong; downloading
            // again cannot change that. Any other outcome forgets it.
            let mut last_wrong_md5: Option<String> = None;
            let attempts = with_retries(
                &client,
                &file.name,
                opts.retries,
                Some(&opts.stop),
                || download_file(&client, &identifier, &file, &dest_dir, &opts, prog_ref),
                |e| match e {
                    IaError::ChecksumMismatch {
                        file: name,
                        expected,
                        actual,
                        kept,
                    } if last_wrong_md5.as_deref() == Some(actual.as_str()) => {
                        warn!(
                            file = %file.name,
                            expected = %expected,
                            actual = %actual,
                            "same wrong md5 twice in a row; the source is wrong, not the transfer"
                        );
                        ControlFlow::Break(IaError::SourceChecksumMismatch {
                            file: name,
                            expected,
                            actual,
                            kept,
                        })
                    }
                    e => {
                        last_wrong_md5 = match &e {
                            IaError::ChecksumMismatch { actual, .. } => Some(actual.clone()),
                            _ => None,
                        };
                        if e.is_disk_full() {
                            warn!(file = %file.name, "disk full, aborting item");
                            disk_full.store(true, std::sync::atomic::Ordering::Relaxed);
                            return ControlFlow::Break(e);
                        }
                        ControlFlow::Continue(e)
                    }
                },
            )
            .await;
            let last_err = match attempts {
                Ok(result) => return Some(result),
                // The run stopped before this file was sent, or before it
                // finished: nothing to report (see `DownloadOpts::stop`).
                Err(IaError::Interrupted) => return None,
                Err(e) => e,
            };

            let status = DownloadStatus::Failed(last_err.to_string());

            // Notify progress callback so the UI can clean up the file's bar.
            if let Some(ref p) = progress {
                p(DownloadProgress {
                    identifier: identifier.clone(),
                    file_name: file.name.clone(),
                    bytes_downloaded: 0,
                    total_bytes: file.size,
                    status: status.clone(),
                });
            }

            Some(FileDownloadResult {
                file_name: file.name.clone(),
                bytes: 0,
                status,
                elapsed: start.elapsed(),
            })
        });

        handles.push((file_name, handle));
    }

    // Collect results
    let mut results = Vec::new();
    let mut files_stopped = 0;
    for (file_name, handle) in handles {
        match handle.await {
            Ok(Some(result)) => results.push(result),
            Ok(None) => files_stopped += 1,
            Err(e) => results.push(FileDownloadResult {
                file_name,
                bytes: 0,
                status: DownloadStatus::Failed(format!("task panic: {e}")),
                elapsed: start.elapsed(),
            }),
        }
    }

    // If any file hit disk-full, propagate as an item-level error so the
    // caller (e.g. batch download with disk pool) can failover to another disk.
    if disk_full.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(IaError::DiskFull {
            path: dest_dir.clone(),
        });
    }

    let files_downloaded = results
        .iter()
        .filter(|r| r.status == DownloadStatus::Complete)
        .count();
    let files_skipped = results
        .iter()
        .filter(|r| matches!(r.status, DownloadStatus::Skipped(_)))
        .count();
    let files_failed = results
        .iter()
        .filter(|r| matches!(r.status, DownloadStatus::Failed(_)))
        .count();
    let bytes_total = results.iter().map(|r| r.bytes).sum();

    Ok(ItemDownloadResult {
        identifier: identifier.to_string(),
        files_total,
        files_downloaded,
        files_skipped,
        files_failed,
        files_stopped,
        bytes_total,
        elapsed: start.elapsed(),
        results,
    })
}

/// Remove a partially-downloaded item directory.
///
/// Call this before retrying an item on a different disk to avoid leaving
/// orphan files on the full disk. Removes `<destdir>/<identifier>/` and
/// everything inside it. Silently ignores errors (the directory may not
/// exist if the download failed before any files were written).
pub async fn cleanup_item_dir(destdir: &Path, identifier: &str) {
    let item_dir = destdir.join(identifier);
    if item_dir.is_dir() {
        info!(item = identifier, dir = %item_dir.display(), "cleaning up partial download");
        if let Err(e) = fs::remove_dir_all(&item_dir).await {
            warn!(item = identifier, error = %e, "failed to clean up partial download directory");
        }
    }
}

/// Result of downloading a batch of items.
#[derive(Debug)]
pub struct BatchDownloadResult {
    pub items_total: usize,
    pub items_succeeded: usize,
    pub items_failed: usize,
    pub files_downloaded: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub bytes_total: u64,
    pub elapsed: Duration,
    pub item_results: Vec<std::result::Result<ItemDownloadResult, (String, IaError)>>,
}

/// Aggregate per-item results into a [`BatchDownloadResult`].
pub fn collect_batch_results(
    items_total: usize,
    item_results: Vec<std::result::Result<ItemDownloadResult, (String, IaError)>>,
    elapsed: Duration,
) -> BatchDownloadResult {
    let items_succeeded = item_results.iter().filter(|r| r.is_ok()).count();
    let items_failed = item_results.iter().filter(|r| r.is_err()).count();
    let files_downloaded: usize = item_results
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .map(|r| r.files_downloaded)
        .sum();
    let files_skipped: usize = item_results
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .map(|r| r.files_skipped)
        .sum();
    let files_failed: usize = item_results
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .map(|r| r.files_failed)
        .sum();
    let bytes_total: u64 = item_results
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .map(|r| r.bytes_total)
        .sum();

    BatchDownloadResult {
        items_total,
        items_succeeded,
        items_failed,
        files_downloaded,
        files_skipped,
        files_failed,
        bytes_total,
        elapsed,
        item_results,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_config(server_uri: &str) -> crate::config::IaConfig {
        let mut config = crate::config::IaConfig::default();
        let host = server_uri
            .strip_prefix("http://")
            .or_else(|| server_uri.strip_prefix("https://"))
            .unwrap_or(server_uri);
        config.general.host = host.to_string();
        config.general.secure = false;
        config
    }

    /// A file with no md5, so it is not verified; tests about verification
    /// use [`test_file_meta_with_md5`].
    fn test_file_meta(name: &str, size: u64) -> FileMetadata {
        FileMetadata {
            name: name.to_string(),
            source: Some("original".to_string()),
            format: None,
            md5: None,
            size: Some(size),
            mtime: Some(1700000000),
            sha1: None,
            crc32: None,
            original: None,
            rotation: None,
            extra: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn download_single_file() {
        let mock_server = MockServer::start().await;
        let body = b"hello world test content";

        Mock::given(method("GET"))
            .and(path("/download/test-item/test.txt"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body.to_vec())
                    .insert_header("Last-Modified", "Thu, 01 Jan 2024 00:00:00 GMT"),
            )
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("test.txt", body.len() as u64);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, body.len() as u64);

        let content = std::fs::read_to_string(dir.path().join("test.txt")).unwrap();
        assert_eq!(content, "hello world test content");
    }

    /// A plain 200 with no Last-Modified: the finished file gets the mtime
    /// from the item's metadata.
    #[tokio::test]
    async fn finished_file_takes_metadata_mtime_when_no_last_modified() {
        let mock_server = MockServer::start().await;
        let body = b"hello world test content";
        Mock::given(method("GET"))
            .and(path("/download/test-item/test.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("test.txt", body.len() as u64); // mtime 1700000000

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(mtime_secs(&dir.path().join("test.txt")), 1_700_000_000);
    }

    /// A plain 200 with Last-Modified: the header wins over the metadata
    /// mtime.
    #[tokio::test]
    async fn finished_file_takes_last_modified_header_over_metadata_mtime() {
        let mock_server = MockServer::start().await;
        let body = b"hello world test content";
        // 1500000000 = Fri, 14 Jul 2017 02:40:00 GMT
        Mock::given(method("GET"))
            .and(path("/download/test-item/test.txt"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body.to_vec())
                    .insert_header("Last-Modified", "Fri, 14 Jul 2017 02:40:00 GMT"),
            )
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("test.txt", body.len() as u64); // mtime 1700000000

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(mtime_secs(&dir.path().join("test.txt")), 1_500_000_000);
    }

    #[tokio::test]
    async fn skip_existing_file_with_matching_size_and_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("existing.txt");
        std::fs::write(&file_path, "content").unwrap();

        // Set a known mtime on the local file
        let mtime = 1700000000u64;
        filetime::set_file_mtime(
            &file_path,
            filetime::FileTime::from_unix_time(mtime as i64, 0),
        )
        .unwrap();

        let file = FileMetadata {
            name: "existing.txt".to_string(),
            size: Some(7), // "content".len()
            mtime: Some(mtime),
            ..test_file_meta("existing.txt", 7)
        };

        // We don't even need a real server for skip
        let client = IaClient::from_config(crate::config::IaConfig::default()).unwrap();
        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert!(matches!(result.status, DownloadStatus::Skipped(_)));
    }

    #[tokio::test]
    async fn dry_run_does_not_download() {
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("test.txt", 1000);

        let client = IaClient::from_config(crate::config::IaConfig::default()).unwrap();
        let opts = DownloadOpts {
            dry_run: true,
            ..Default::default()
        };

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None)
            .await
            .unwrap();

        assert!(matches!(result.status, DownloadStatus::Skipped(_)));
        assert!(!dir.path().join("test.txt").exists());
    }

    #[tokio::test]
    async fn creates_subdirectories_for_nested_files() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/download/test-item/subdir%2Ftest.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"data".to_vec()))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("subdir/test.txt", 4);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert!(dir.path().join("subdir/test.txt").exists());
    }

    #[tokio::test]
    async fn download_item_concurrently() {
        let mock_server = MockServer::start().await;

        // Mock metadata endpoint
        Mock::given(method("GET"))
            .and(path("/metadata/test-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"identifier": "test-item"},
                "files": [
                    {"name": "a.txt", "size": "5", "source": "original"},
                    {"name": "b.txt", "size": "5", "source": "original"},
                    {"name": "c.txt", "size": "5", "source": "original"}
                ]
            })))
            .mount(&mock_server)
            .await;

        // Mock file downloads
        for name in &["a.txt", "b.txt", "c.txt"] {
            Mock::given(method("GET"))
                .and(path(format!("/download/test-item/{name}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
                .mount(&mock_server)
                .await;
        }

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let semaphore = Arc::new(Semaphore::new(2));

        let result = download_item(&client, "test-item", &opts, semaphore, None)
            .await
            .unwrap();

        assert_eq!(result.files_total, 3);
        assert_eq!(result.files_downloaded, 3);
        assert_eq!(result.files_failed, 0);
        assert!(dir.path().join("test-item/a.txt").exists());
        assert!(dir.path().join("test-item/b.txt").exists());
        assert!(dir.path().join("test-item/c.txt").exists());
    }

    #[tokio::test]
    async fn redownload_file_with_matching_size_but_different_mtime() {
        // When the file has the right size but a different mtime, it should
        // be re-downloaded — both size and mtime must match to skip.
        let mock_server = MockServer::start().await;
        let body = b"hello";

        Mock::given(method("GET"))
            .and(path("/download/test-item/data.bin"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body.to_vec())
                    .insert_header("last-modified", "Tue, 14 Nov 2023 22:13:20 GMT"),
            )
            .mount(&mock_server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("data.bin");
        std::fs::write(&file_path, "hello").unwrap();

        // Set local mtime to something different from the metadata mtime
        filetime::set_file_mtime(
            &file_path,
            filetime::FileTime::from_unix_time(1700000099, 0),
        )
        .unwrap();

        let file = FileMetadata {
            name: "data.bin".to_string(),
            size: Some(5),           // matches "hello".len()
            mtime: Some(1700000000), // different from the 1700000099 we set
            ..test_file_meta("data.bin", 5)
        };

        let mut config = crate::config::IaConfig::default();
        let host = mock_server
            .uri()
            .strip_prefix("http://")
            .unwrap()
            .to_string();
        config.general.host = host;
        config.general.secure = false;
        let client = IaClient::from_config(config).unwrap();

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert!(
            !matches!(result.status, DownloadStatus::Skipped(_)),
            "file with matching size but different mtime should be re-downloaded"
        );
    }

    #[tokio::test]
    async fn resume_handles_200_response_without_corruption() {
        // When the server ignores Range and returns 200 (full content),
        // the .part file should be truncated before writing to prevent
        // appending full content to existing partial data.
        let mock_server = MockServer::start().await;
        let body = b"full content here";

        Mock::given(method("GET"))
            .and(path("/download/test-item/resume.txt"))
            .respond_with(
                ResponseTemplate::new(200) // 200, NOT 206
                    .set_body_bytes(body.to_vec()),
            )
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();

        // Create a .part file simulating a previous partial download
        let part_path = dir.path().join("resume.txt.part");
        std::fs::write(&part_path, "partial da").unwrap(); // 10 bytes

        let file = test_file_meta("resume.txt", body.len() as u64);
        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        // The file should contain ONLY the full response, not "partial da" + full response
        let content = std::fs::read_to_string(dir.path().join("resume.txt")).unwrap();
        assert_eq!(content, "full content here");
        assert_eq!(result.bytes, body.len() as u64);
    }

    #[tokio::test]
    async fn forbidden_file_is_not_retried() {
        let mock_server = MockServer::start().await;

        let guard = Mock::given(method("GET"))
            .and(path("/download/test-item/restricted.txt"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Access denied"))
            .expect(1) // Must be called exactly once — no retries
            .mount_as_scoped(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("restricted.txt", 100);
        let opts = DownloadOpts {
            retries: 3,
            ..Default::default()
        };

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, IaError::Http { status: 403, .. }));

        drop(guard); // triggers expect(1) assertion
    }

    #[tokio::test]
    async fn forbidden_item_files_fail_immediately() {
        let mock_server = MockServer::start().await;

        // Mock metadata endpoint
        Mock::given(method("GET"))
            .and(path("/metadata/restricted-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"identifier": "restricted-item"},
                "files": [
                    {"name": "a.txt", "size": "5", "source": "original"},
                    {"name": "b.txt", "size": "5", "source": "original"}
                ]
            })))
            .mount(&mock_server)
            .await;

        // Both files return 403 — should be hit exactly once each (no retries)
        for name in &["a.txt", "b.txt"] {
            Mock::given(method("GET"))
                .and(path(format!("/download/restricted-item/{name}")))
                .respond_with(ResponseTemplate::new(403).set_body_string("Access denied"))
                .expect(1)
                .mount(&mock_server)
                .await;
        }

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            retries: 3,
            ..Default::default()
        };
        let semaphore = Arc::new(Semaphore::new(2));

        let result = download_item(&client, "restricted-item", &opts, semaphore, None)
            .await
            .unwrap();

        assert_eq!(result.files_total, 2);
        assert_eq!(result.files_failed, 2);
        assert_eq!(result.files_downloaded, 0);
        for r in &result.results {
            match &r.status {
                DownloadStatus::Failed(msg) => {
                    assert!(msg.contains("403"), "error should mention 403: {msg}")
                }
                other => panic!("expected Failed, got {:?}", other),
            }
        }
    }

    #[tokio::test]
    async fn server_error_returns_err() {
        let mock_server = MockServer::start().await;

        // download_file uses the no-redirect client (no retry middleware),
        // so a 500 returns Err immediately. App-level retry is handled by
        // download_item's retry loop, not here.
        let guard = Mock::given(method("GET"))
            .and(path("/download/test-item/flaky.txt"))
            .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
            .expect(1)
            .mount_as_scoped(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("flaky.txt", 100);
        let opts = DownloadOpts {
            retries: 1,
            ..Default::default()
        };

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None).await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            IaError::Http { status: 500, .. }
        ));
        drop(guard);
    }

    // -- Path traversal security tests (CVE-2025-58438 equivalent) --

    #[test]
    fn rejects_parent_traversal() {
        let dir = Path::new("/tmp/downloads");
        assert!(matches!(
            validate_download_path(dir, "../etc/passwd"),
            Err(IaError::PathTraversal { .. })
        ));
        assert!(matches!(
            validate_download_path(dir, "../../root/.bashrc"),
            Err(IaError::PathTraversal { .. })
        ));
        assert!(matches!(
            validate_download_path(dir, "subdir/../../etc/shadow"),
            Err(IaError::PathTraversal { .. })
        ));
    }

    #[test]
    fn rejects_absolute_paths() {
        let dir = Path::new("/tmp/downloads");
        assert!(matches!(
            validate_download_path(dir, "/etc/passwd"),
            Err(IaError::PathTraversal { .. })
        ));
    }

    #[test]
    fn rejects_null_bytes() {
        let dir = Path::new("/tmp/downloads");
        assert!(matches!(
            validate_download_path(dir, "file\0name.txt"),
            Err(IaError::PathTraversal { .. })
        ));
    }

    #[test]
    fn rejects_control_characters() {
        let dir = Path::new("/tmp/downloads");
        assert!(matches!(
            validate_download_path(dir, "file\x01name.txt"),
            Err(IaError::PathTraversal { .. })
        ));
        assert!(matches!(
            validate_download_path(dir, "file\x0aname.txt"),
            Err(IaError::PathTraversal { .. })
        ));
        assert!(matches!(
            validate_download_path(dir, "file\x1fname.txt"),
            Err(IaError::PathTraversal { .. })
        ));
    }

    #[test]
    fn rejects_empty_name() {
        let dir = Path::new("/tmp/downloads");
        assert!(matches!(
            validate_download_path(dir, ""),
            Err(IaError::PathTraversal { .. })
        ));
    }

    #[test]
    fn allows_legitimate_nested_paths() {
        let dir = Path::new("/tmp/downloads");
        let result = validate_download_path(dir, "subdir/test.txt");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Path::new("/tmp/downloads/subdir/test.txt"));

        let result = validate_download_path(dir, "a/b/c/deep.txt");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Path::new("/tmp/downloads/a/b/c/deep.txt"));
    }

    #[test]
    fn allows_simple_filenames() {
        let dir = Path::new("/tmp/downloads");
        assert!(validate_download_path(dir, "test.txt").is_ok());
        assert!(validate_download_path(dir, "file with spaces.txt").is_ok());
        assert!(validate_download_path(dir, "image.jpg").is_ok());
        assert!(validate_download_path(dir, "archive.tar.gz").is_ok());
    }

    #[test]
    fn allows_dot_prefixed_filenames() {
        let dir = Path::new("/tmp/downloads");
        assert!(validate_download_path(dir, ".hidden").is_ok());
        assert!(validate_download_path(dir, ".gitignore").is_ok());
    }

    #[test]
    fn rejects_deeply_nested_traversal() {
        let dir = Path::new("/tmp/downloads");
        // Even if there are legitimate components before the traversal
        assert!(matches!(
            validate_download_path(dir, "a/b/c/../../../etc/passwd"),
            Err(IaError::PathTraversal { .. })
        ));
    }

    #[test]
    fn rejects_curdir_then_traversal() {
        let dir = Path::new("/tmp/downloads");
        // CurDir (.) is harmless, but ParentDir (..) after it must still be caught
        assert!(matches!(
            validate_download_path(dir, "./../../etc/passwd"),
            Err(IaError::PathTraversal { .. })
        ));
        assert!(matches!(
            validate_download_path(dir, "././../secret"),
            Err(IaError::PathTraversal { .. })
        ));
    }

    #[tokio::test]
    async fn download_rejects_traversal_filename() {
        // Integration test: verify download_file returns PathTraversal error
        // without making any HTTP requests (fails before network call).
        let client = IaClient::from_config(crate::config::IaConfig::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("../../../etc/passwd", 100);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        assert!(matches!(result, Err(IaError::PathTraversal { .. })));

        // Verify no files were created outside the temp dir
        assert!(!Path::new("/etc/passwd.part").exists());
    }

    #[tokio::test]
    async fn download_rejects_absolute_path_filename() {
        let client = IaClient::from_config(crate::config::IaConfig::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("/etc/passwd", 100);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        assert!(matches!(result, Err(IaError::PathTraversal { .. })));
    }

    #[test]
    fn path_traversal_is_not_retryable() {
        let err = IaError::PathTraversal {
            path: "../etc/passwd".into(),
            dest_dir: "/tmp/downloads".into(),
        };
        assert!(!err.is_retryable());
    }

    // -- Download size validation tests --

    #[tokio::test]
    async fn download_aborts_on_oversized_response() {
        let mock_server = MockServer::start().await;
        // File metadata says 10 bytes, but server sends 100 bytes.
        // Max allowed = 10 + max(10/10, 1024) = 10 + 1024 = 1034 bytes.
        // But we'll send way more than that.
        let oversized_body = vec![b'X'; 2048];

        Mock::given(method("GET"))
            .and(path("/download/test-item/small.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(oversized_body))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("small.txt", 10);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        assert!(matches!(result, Err(IaError::DownloadTooLarge { .. })));

        // .part file should be cleaned up
        assert!(!dir.path().join("small.txt.part").exists());
    }

    #[tokio::test]
    async fn oversized_body_within_tolerance_is_permanent_and_deletes_part() {
        let mock_server = MockServer::start().await;
        // File metadata says 100 bytes. The mid-stream too-large abort only
        // fires past 100 + max(10, 1024) = 1124, so 105 bytes stream to the
        // end. A .part longer than the file is not a prefix of anything, so
        // the count check fails permanently and removes it.
        let body = vec![b'Y'; 105];

        Mock::given(method("GET"))
            .and(path("/download/test-item/normal.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("normal.txt", 100);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match result {
            Err(IaError::ServerSizeMismatch {
                metadata_size,
                server_size,
                ..
            }) => {
                assert_eq!(metadata_size, 100);
                assert_eq!(server_size, 105);
            }
            other => panic!("expected ServerSizeMismatch, got {other:?}"),
        }
        assert!(!dir.path().join("normal.txt.part").exists());
        assert!(!dir.path().join("normal.txt").exists());
    }

    /// The oversize rule also covers a resumed stream: the 206's
    /// Content-Range total agrees with the metadata, but the body keeps
    /// going past the end it declared.
    #[tokio::test]
    async fn oversized_resume_body_deletes_part() {
        use wiremock::matchers::header_exists;
        let mock_server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("disk.img.part"), b"AAAAA").unwrap();
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .and(header_exists("Range"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(vec![b'B'; 27])
                    .insert_header("Content-Range", "bytes 5-29/30"),
            )
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let file = test_file_meta("disk.img", 30);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match result {
            Err(IaError::ServerSizeMismatch {
                metadata_size,
                server_size,
                ..
            }) => {
                assert_eq!(metadata_size, 30);
                assert_eq!(server_size, 32);
            }
            other => panic!("expected ServerSizeMismatch, got {other:?}"),
        }
        assert!(!dir.path().join("disk.img.part").exists());
        assert!(!dir.path().join("disk.img").exists());
    }

    /// Through the outer retry loop an oversize body is tried exactly once:
    /// the error is permanent, so no retry and no second request.
    #[tokio::test]
    async fn oversized_body_is_not_retried() {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/long-item/normal.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'Y'; 105]))
            .expect(1)
            .mount(&mock_server)
            .await;

        let item = ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single("long-item".to_string())),
                ..Default::default()
            },
            files: vec![test_file_meta("normal.txt", 100)],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        };

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            retries: 2,
            ..Default::default()
        };
        let semaphore = Arc::new(Semaphore::new(1));

        let result =
            download_item_with_metadata(&client, "long-item", &item, &opts, semaphore, None)
                .await
                .unwrap();

        assert_eq!(result.files_failed, 1, "{result:?}");
        assert_eq!(result.files_downloaded, 0);
        assert!(!dir.path().join("long-item/normal.txt.part").exists());
        assert!(!dir.path().join("long-item/normal.txt").exists());
    }

    #[test]
    fn download_too_large_is_not_retryable() {
        let err = IaError::DownloadTooLarge {
            file: "test.txt".into(),
            expected: 100,
            received: 2000,
        };
        assert!(!err.is_retryable());
    }

    // -- Symlink and TOCTOU security tests --

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_in_download_path_detected() {
        // Create a temp dir with a symlink pointing outside
        let dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();

        // Create a symlink: dest_dir/evil -> /some/other/place
        let symlink_path = dir.path().join("evil");
        std::os::unix::fs::symlink(target_dir.path(), &symlink_path).unwrap();

        // Try to download a file into the symlinked directory
        let client = IaClient::from_config(crate::config::IaConfig::default()).unwrap();
        let file = test_file_meta("evil/payload.txt", 100);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        assert!(
            matches!(result, Err(IaError::PathTraversal { .. })),
            "symlink in download path should be detected: {result:?}"
        );

        // Verify no file was written through the symlink
        assert!(!target_dir.path().join("payload.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_in_nested_download_path_detected() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();

        // Create legitimate dir, then symlink inside it
        std::fs::create_dir_all(dir.path().join("legit")).unwrap();
        let symlink_path = dir.path().join("legit/evil");
        std::os::unix::fs::symlink(target_dir.path(), &symlink_path).unwrap();

        let client = IaClient::from_config(crate::config::IaConfig::default()).unwrap();
        let file = test_file_meta("legit/evil/payload.txt", 100);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        assert!(
            matches!(result, Err(IaError::PathTraversal { .. })),
            "nested symlink should be detected: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn part_file_symlink_skips_resume() {
        // If .part file is a symlink, resume should be skipped (not followed).
        // The download should start fresh instead of appending to the symlink target.
        let mock_server = MockServer::start().await;
        let body = b"fresh content";

        Mock::given(method("GET"))
            .and(path("/download/test-item/data.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();

        // Create a symlink .part file pointing to another location
        let target_file = target_dir.path().join("target.txt");
        std::fs::write(&target_file, "original content").unwrap();
        let part_path = dir.path().join("data.txt.part");
        std::os::unix::fs::symlink(&target_file, &part_path).unwrap();

        let file = test_file_meta("data.txt", body.len() as u64);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        // The symlink target should NOT have been modified
        let target_content = std::fs::read_to_string(&target_file).unwrap();
        assert_eq!(
            target_content, "original content",
            "symlink target should not be modified"
        );
    }

    /// A symlink `.part` is removed before the resume offset is read (#25),
    /// so no Range request is ever shaped by a planted link: the first
    /// attempt sends a plain GET and completes with the right bytes. Before
    /// the fix the link's target length went out as the Range offset, the
    /// 206 tail landed at offset 0 of a fresh `.part`, and a second run
    /// could resume that tail into a wrong file of the right length.
    #[cfg(unix)]
    #[tokio::test]
    async fn part_file_symlink_is_removed_before_the_range_request() {
        use wiremock::matchers::header_exists;

        let mock_server = MockServer::start().await;
        let full_body = b"complete file data here";

        // If a Range request still went out, this 206 would answer it and
        // the download could not come out right.
        Mock::given(method("GET"))
            .and(path("/download/test-item/ranged.txt"))
            .and(header_exists("Range"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(b"data here".to_vec())
                    .insert_header("Content-Range", "bytes 14-22/23"),
            )
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/ranged.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(full_body.to_vec()))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let target_file = target_dir.path().join("target.txt");
        std::fs::write(&target_file, "original content").unwrap(); // 16 bytes
        let part_path = dir.path().join("ranged.txt.part");
        std::os::unix::fs::symlink(&target_file, &part_path).unwrap();
        let file = test_file_meta("ranged.txt", full_body.len() as u64);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(
            std::fs::read(dir.path().join("ranged.txt")).unwrap(),
            full_body
        );
        let final_meta = std::fs::symlink_metadata(dir.path().join("ranged.txt")).unwrap();
        assert!(!final_meta.file_type().is_symlink());
        assert!(
            std::fs::symlink_metadata(&part_path).is_err(),
            "link removed"
        );
        assert_eq!(
            std::fs::read_to_string(&target_file).unwrap(),
            "original content",
            "symlink target must not be modified"
        );
        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{requests:#?}");
        assert!(requests[0].headers.get("range").is_none(), "no Range sent");
    }

    #[tokio::test]
    async fn html_error_body_is_stripped() {
        let mock_server = MockServer::start().await;

        let html_body = r#"<!DOCTYPE html>
<html lang="en"><head><title>Item not available</title></head>
<body><h1>Item not available</h1></body></html>"#;

        Mock::given(method("GET"))
            .and(path("/download/test-item/restricted.txt"))
            .respond_with(ResponseTemplate::new(403).set_body_string(html_body))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("restricted.txt", 100);

        let err = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap_err();

        match &err {
            IaError::Http {
                status, message, ..
            } => {
                assert_eq!(*status, 403);
                // Message should be the canonical reason, not HTML
                assert_eq!(message, "Forbidden");
                assert!(!message.contains("<!DOCTYPE"));
                assert!(!message.contains("<html"));
            }
            other => panic!("expected Http error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn plain_text_error_body_is_preserved() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/download/test-item/gone.txt"))
            .respond_with(ResponseTemplate::new(404).set_body_string("No such file"))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("gone.txt", 100);

        let err = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap_err();

        match &err {
            IaError::Http {
                status, message, ..
            } => {
                assert_eq!(*status, 404);
                assert_eq!(message, "No such file");
            }
            other => panic!("expected Http error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn auth_header_sent_when_credentials_configured() {
        use wiremock::matchers::header;

        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/download/test-item/secret.txt"))
            .and(header("Authorization", "LOW test_access:test_secret"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"secret content".to_vec()))
            .mount(&mock_server)
            .await;

        let mut config = mock_config(&mock_server.uri());
        config.s3_access = Some("test_access".to_string());
        config.s3_secret = Some("test_secret".to_string());
        let client = IaClient::from_config(config).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("secret.txt", 14);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        let content = std::fs::read_to_string(dir.path().join("secret.txt")).unwrap();
        assert_eq!(content, "secret content");
    }

    #[tokio::test]
    async fn no_auth_header_when_no_credentials() {
        let mock_server = MockServer::start().await;

        // This mock only matches requests WITHOUT an Authorization header.
        // If an auth header is sent, wiremock returns 404, failing the test.
        Mock::given(method("GET"))
            .and(path("/download/test-item/public.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"public content".to_vec()))
            .mount(&mock_server)
            .await;

        // No s3 credentials configured
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("public.txt", 14);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);

        // Verify the request was received (confirms no unexpected auth header issue)
        let requests = mock_server.received_requests().await.unwrap();
        let download_req = requests
            .iter()
            .find(|r| r.url.path().contains("public.txt"))
            .expect("download request should have been made");
        assert!(
            !download_req.headers.contains_key("Authorization"),
            "should not send Authorization header without credentials"
        );
    }

    #[tokio::test]
    async fn auth_header_preserved_across_redirect() {
        use wiremock::matchers::header;

        let mock_server = MockServer::start().await;

        // First request returns a redirect (simulating archive.org → data node).
        Mock::given(method("GET"))
            .and(path("/download/test-item/secret.txt"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/data/secret.txt", mock_server.uri())),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        // Redirected request must have the Authorization header.
        Mock::given(method("GET"))
            .and(path("/data/secret.txt"))
            .and(header("Authorization", "LOW test_access:test_secret"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"secret content".to_vec()))
            .expect(1)
            .mount(&mock_server)
            .await;

        let mut config = mock_config(&mock_server.uri());
        config.s3_access = Some("test_access".to_string());
        config.s3_secret = Some("test_secret".to_string());
        let client = IaClient::from_config(config).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("secret.txt", 14);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        let content = std::fs::read_to_string(dir.path().join("secret.txt")).unwrap();
        assert_eq!(content, "secret content");
    }

    // -- collect_batch_results tests --

    fn mock_item_result(
        id: &str,
        downloaded: usize,
        skipped: usize,
        failed: usize,
        bytes: u64,
    ) -> ItemDownloadResult {
        ItemDownloadResult {
            identifier: id.to_string(),
            files_total: downloaded + skipped + failed,
            files_downloaded: downloaded,
            files_skipped: skipped,
            files_failed: failed,
            files_stopped: 0,
            bytes_total: bytes,
            elapsed: Duration::from_millis(100),
            results: vec![],
        }
    }

    #[test]
    fn collect_batch_all_success() {
        let results = vec![
            Ok(mock_item_result("a", 3, 1, 0, 3000)),
            Ok(mock_item_result("b", 2, 0, 0, 2000)),
            Ok(mock_item_result("c", 1, 2, 1, 1000)),
        ];
        let batch = collect_batch_results(3, results, Duration::from_secs(1));
        assert_eq!(batch.items_total, 3);
        assert_eq!(batch.items_succeeded, 3);
        assert_eq!(batch.items_failed, 0);
        assert_eq!(batch.files_downloaded, 6); // 3+2+1
        assert_eq!(batch.files_skipped, 3); // 1+0+2
        assert_eq!(batch.files_failed, 1); // 0+0+1
        assert_eq!(batch.bytes_total, 6000); // 3000+2000+1000
    }

    #[test]
    fn collect_batch_all_failures() {
        let results: Vec<std::result::Result<ItemDownloadResult, (String, IaError)>> = vec![
            Err(("item-a".into(), IaError::NotFound("item-a".into()))),
            Err(("item-b".into(), IaError::NotFound("item-b".into()))),
        ];
        let batch = collect_batch_results(2, results, Duration::from_secs(1));
        assert_eq!(batch.items_total, 2);
        assert_eq!(batch.items_succeeded, 0);
        assert_eq!(batch.items_failed, 2);
        assert_eq!(batch.files_downloaded, 0);
        assert_eq!(batch.files_skipped, 0);
        assert_eq!(batch.files_failed, 0);
        assert_eq!(batch.bytes_total, 0);
    }

    #[test]
    fn collect_batch_mixed() {
        let results: Vec<std::result::Result<ItemDownloadResult, (String, IaError)>> = vec![
            Ok(mock_item_result("ok-item", 5, 2, 1, 5000)),
            Err(("bad-item".into(), IaError::NotFound("bad-item".into()))),
        ];
        let batch = collect_batch_results(2, results, Duration::from_secs(1));
        assert_eq!(batch.items_total, 2);
        assert_eq!(batch.items_succeeded, 1);
        assert_eq!(batch.items_failed, 1);
        assert_eq!(batch.files_downloaded, 5);
        assert_eq!(batch.files_skipped, 2);
        assert_eq!(batch.files_failed, 1);
        assert_eq!(batch.bytes_total, 5000);
    }

    #[test]
    fn collect_batch_empty() {
        let results: Vec<std::result::Result<ItemDownloadResult, (String, IaError)>> = vec![];
        let batch = collect_batch_results(0, results, Duration::from_secs(0));
        assert_eq!(batch.items_total, 0);
        assert_eq!(batch.items_succeeded, 0);
        assert_eq!(batch.items_failed, 0);
        assert_eq!(batch.files_downloaded, 0);
        assert_eq!(batch.files_skipped, 0);
        assert_eq!(batch.files_failed, 0);
        assert_eq!(batch.bytes_total, 0);
    }

    // -- download_item_with_metadata test --

    #[tokio::test]
    async fn download_item_with_metadata_skips_metadata_fetch() {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};

        let mock_server = MockServer::start().await;

        // NO metadata mock — we pass the metadata directly.
        // If the function tries to fetch metadata, the request will 404 / go unmatched.

        // Mock file download endpoints
        for name in &["x.txt", "y.txt"] {
            Mock::given(method("GET"))
                .and(path(format!("/download/pre-meta/{name}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"data!".to_vec()))
                .mount(&mock_server)
                .await;
        }

        let item = ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single("pre-meta".to_string())),
                ..Default::default()
            },
            files: vec![test_file_meta("x.txt", 5), test_file_meta("y.txt", 5)],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        };

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let semaphore = Arc::new(Semaphore::new(2));

        let result =
            download_item_with_metadata(&client, "pre-meta", &item, &opts, semaphore, None)
                .await
                .unwrap();

        assert_eq!(result.files_total, 2);
        assert_eq!(result.files_downloaded, 2);
        assert_eq!(result.files_failed, 0);
        assert!(dir.path().join("pre-meta/x.txt").exists());
        assert!(dir.path().join("pre-meta/y.txt").exists());

        // Verify no metadata request was made
        let requests = mock_server.received_requests().await.unwrap();
        let metadata_requests: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path().contains("/metadata/"))
            .collect();
        assert!(
            metadata_requests.is_empty(),
            "download_item_with_metadata should not fetch metadata"
        );
    }

    // -- cleanup_item_dir tests --

    #[tokio::test]
    async fn cleanup_item_dir_removes_directory() {
        let dir = tempfile::tempdir().unwrap();
        let item_dir = dir.path().join("my-item");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::write(item_dir.join("file.txt"), "data").unwrap();
        std::fs::write(item_dir.join("file.txt.part"), "partial").unwrap();

        cleanup_item_dir(dir.path(), "my-item").await;

        assert!(!item_dir.exists(), "item directory should be removed");
    }

    #[tokio::test]
    async fn cleanup_item_dir_noop_if_missing() {
        let dir = tempfile::tempdir().unwrap();
        // Should not panic or error when the directory doesn't exist
        cleanup_item_dir(dir.path(), "nonexistent-item").await;
    }

    // -- disk-full propagation test --

    #[tokio::test]
    async fn download_item_with_metadata_propagates_disk_full() {
        // Simulate disk-full by writing to a read-only directory. We can't
        // actually trigger StorageFull in a test, but we CAN verify the
        // propagation logic by testing that download_item_with_metadata
        // returns Err(DiskFull) when a file write fails and is_disk_full()
        // is true.
        //
        // Strategy: use a mock server that returns a valid response, but
        // point the destdir at a path where writes will fail. On macOS/Linux,
        // making the item subdirectory read-only after creation doesn't help
        // because create_dir_all succeeds. Instead, we use a file where a
        // directory is expected — download_file will fail creating subdirs.
        //
        // This test verifies that the error from download_file propagates
        // up through download_item_with_metadata as Err, rather than being
        // swallowed into Ok(ItemDownloadResult{files_failed > 0}).
        //
        // For the actual disk-full scenario, we verify via the is_retryable
        // and is_disk_full unit tests that StorageFull IO errors are correctly
        // classified — the download_item_with_metadata code then uses
        // is_disk_full() to decide whether to propagate.

        // The actual disk-full propagation is tested end-to-end in the CLI
        // integration tests (download_search_list.rs). Here we test the
        // cleanup_item_dir + collect_batch_results plumbing.
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};

        let mock_server = MockServer::start().await;

        // Return a large response to trigger writes
        let large_body = vec![b'x'; 1024];
        Mock::given(method("GET"))
            .and(path("/download/disk-test/big.txt"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(large_body)
                    .insert_header("content-length", "1024"),
            )
            .mount(&mock_server)
            .await;

        let item = ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single("disk-test".to_string())),
                ..Default::default()
            },
            files: vec![test_file_meta("big.txt", 1024)],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        };

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();

        // Use a path that doesn't exist and can't be created (file as parent)
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("disk-test");
        // Create a file where the item directory should go — this causes
        // create_dir_all to fail with "Not a directory"
        std::fs::write(&blocker, "I am a file, not a directory").unwrap();

        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let semaphore = Arc::new(Semaphore::new(2));

        let result =
            download_item_with_metadata(&client, "disk-test", &item, &opts, semaphore, None).await;

        // The file write fails (because the item subdir can't be created),
        // but this is NOT a disk-full error, so it should be collected into
        // Ok(ItemDownloadResult) with files_failed > 0 — NOT propagated as Err.
        // This verifies the selective propagation: only disk-full triggers Err.
        match result {
            Ok(r) => {
                assert_eq!(r.files_failed, 1, "file should fail (not a directory)");
                assert_eq!(r.files_downloaded, 0);
            }
            Err(e) => {
                // Also acceptable if the IO error propagates — the key thing
                // is that it's NOT DiskFull
                assert!(
                    !e.is_disk_full(),
                    "non-disk-full IO error should not be reported as DiskFull: {e}"
                );
            }
        }
    }

    #[tokio::test]
    async fn redirect_to_non_archive_org_blocked() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/download/test-item/evil.txt"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", "https://evil.example.com/steal"),
            )
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("evil.txt", 100);

        let err = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap_err();

        match &err {
            IaError::Http { message, .. } => {
                assert!(
                    message.contains("non-archive.org"),
                    "should mention non-archive.org: {message}"
                );
            }
            other => panic!("expected Http error, got: {other:?}"),
        }
    }

    // --- inline checksum + Verifying event tests ---

    /// Helper: FileMetadata with a specific md5 (not the empty-file default).
    fn test_file_meta_with_md5(name: &str, size: u64, md5: &str) -> FileMetadata {
        let mut m = test_file_meta(name, size);
        m.md5 = Some(md5.to_string());
        m
    }

    /// Compute MD5 hex of a byte slice (for test expectations).
    fn md5_hex(bytes: &[u8]) -> String {
        use md5::{Digest, Md5};
        let mut h = Md5::new();
        h.update(bytes);
        crate::upload::checksum::to_hex(&h.finalize())
    }

    #[tokio::test]
    async fn checksum_inline_hash_matches_server_md5() {
        let body = b"hello inline checksum world".to_vec();
        let expected = md5_hex(&body);

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/a.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta_with_md5("a.txt", body.len() as u64, &expected);

        let opts = DownloadOpts::default();
        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        // .part should be finalized to the real name
        assert!(dir.path().join("a.txt").exists());
        assert!(!dir.path().join("a.txt.part").exists());
    }

    /// Serve `body` for `b.txt` and return a client plus a temp dir.
    async fn mount_body(mock_server: &MockServer, body: &[u8]) -> (IaClient, tempfile::TempDir) {
        Mock::given(method("GET"))
            .and(path("/download/test-item/b.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .mount(mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        (client, tempfile::tempdir().unwrap())
    }

    const WRONG_MD5: &str = "00000000000000000000000000000000";

    /// A failed md5 check keeps the bytes as `<name>.md5-mismatch` and the
    /// error names that path (#14). Nothing is left as `.part`, so the
    /// next attempt starts from byte 0.
    #[tokio::test]
    async fn checksum_mismatch_keeps_the_download_as_md5_mismatch() {
        let body = b"correct content".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, WRONG_MD5);

        let err = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap_err();

        let kept_path = dir.path().join("b.txt.md5-mismatch");
        match &err {
            IaError::ChecksumMismatch {
                expected,
                actual,
                kept,
                ..
            } => {
                assert_eq!(expected, WRONG_MD5);
                assert_eq!(actual, &md5_hex(&body));
                assert_eq!(
                    kept.as_deref(),
                    Some(kept_path.display().to_string().as_str())
                );
            }
            other => panic!("expected ChecksumMismatch, got {other:?}"),
        }
        assert!(err.is_retryable());
        assert_eq!(std::fs::read(&kept_path).unwrap(), body);
        assert!(!dir.path().join("b.txt").exists());
        assert!(!dir.path().join("b.txt.part").exists());
    }

    /// Only one bad copy is kept per file: a new mismatch replaces it.
    #[tokio::test]
    async fn checksum_mismatch_overwrites_an_earlier_kept_copy() {
        let body = b"second bad copy".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let kept_path = dir.path().join("b.txt.md5-mismatch");
        std::fs::write(&kept_path, b"first bad copy, longer than the second").unwrap();
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, WRONG_MD5);

        let err = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(err, IaError::ChecksumMismatch { .. }), "{err:?}");
        assert_eq!(std::fs::read(&kept_path).unwrap(), body);
    }

    /// Once a later attempt verifies, the bad copy has served its purpose
    /// and is removed.
    #[tokio::test]
    async fn verified_download_removes_an_earlier_kept_copy() {
        let body = b"correct content".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let kept_path = dir.path().join("b.txt.md5-mismatch");
        std::fs::write(&kept_path, b"an earlier bad copy").unwrap();
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, &md5_hex(&body));

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), body);
        assert!(!kept_path.exists(), "the earlier bad copy should be gone");
    }

    fn no_verify_opts() -> DownloadOpts {
        DownloadOpts {
            verify: false,
            ..Default::default()
        }
    }

    /// With verification off (--no-verify), a wrong md5 is not noticed and
    /// the file completes; an existing bad copy is left alone, since
    /// nothing was verified and there is no reason to drop evidence.
    #[tokio::test]
    async fn unverified_download_leaves_an_earlier_kept_copy() {
        let body = b"correct content".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let kept_path = dir.path().join("b.txt.md5-mismatch");
        std::fs::write(&kept_path, b"an earlier bad copy").unwrap();
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, WRONG_MD5);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &no_verify_opts(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), body);
        assert_eq!(std::fs::read(&kept_path).unwrap(), b"an earlier bad copy");
    }

    /// Verification is on by default (#13): with no option set, a wrong
    /// md5 fails the download and keeps its bytes as `.md5-mismatch`.
    #[tokio::test]
    async fn default_options_verify_the_md5() {
        let body = b"correct content".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, WRONG_MD5);
        assert!(DownloadOpts::default().verify);
        assert!(!DownloadOpts::default().checksum);

        let err = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(err, IaError::ChecksumMismatch { .. }), "{err:?}");
        assert!(!dir.path().join("b.txt").exists());
        assert!(!dir.path().join("b.txt.part").exists());
        assert_eq!(
            std::fs::read(dir.path().join("b.txt.md5-mismatch")).unwrap(),
            body
        );
    }

    /// -C is the skip check only: with verification off it does not
    /// compare the downloaded bytes either.
    #[tokio::test]
    async fn checksum_skip_without_verify_does_not_verify_the_download() {
        let body = b"correct content".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, WRONG_MD5);
        let opts = DownloadOpts {
            checksum: true,
            verify: false,
            ..Default::default()
        };

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), body);
        assert!(!dir.path().join("b.txt.md5-mismatch").exists());
    }

    /// -C with verification off still skips a local file whose md5 matches,
    /// without a request.
    #[tokio::test]
    async fn checksum_skip_without_verify_still_skips_a_matching_file() {
        let body = b"already here".to_vec();
        let mock_server = MockServer::start().await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.txt"), &body).unwrap();
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, &md5_hex(&body));
        let opts = DownloadOpts {
            checksum: true,
            verify: false,
            ..Default::default()
        };

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None)
            .await
            .unwrap();

        assert_eq!(
            result.status,
            DownloadStatus::Skipped("checksum match".to_string())
        );
        assert!(mock_server.received_requests().await.unwrap().is_empty());
    }

    /// Without -C the skip check is size and mtime only, even with
    /// verification on: a local file whose bytes differ from the md5 but
    /// whose size and mtime match is skipped without being read (no
    /// Verifying event) and without a request.
    #[tokio::test]
    async fn default_skip_check_does_not_read_local_files() {
        let mock_server = MockServer::start().await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("b.txt");
        std::fs::write(&local, b"0123456789").unwrap();
        let mut file = test_file_meta_with_md5("b.txt", 10, WRONG_MD5);
        file.mtime = Some(1_700_000_000);
        filetime::set_file_mtime(&local, filetime::FileTime::from_unix_time(1_700_000_000, 0))
            .unwrap();

        let events: Arc<std::sync::Mutex<Vec<DownloadStatus>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let cb: Arc<dyn Fn(DownloadProgress) + Send + Sync> = Arc::new(move |p| {
            if let Ok(mut v) = captured.lock() {
                v.push(p.status);
            }
        });

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            Some(&*cb),
        )
        .await
        .unwrap();

        assert_eq!(
            result.status,
            DownloadStatus::Skipped("size+mtime match".to_string())
        );
        assert!(mock_server.received_requests().await.unwrap().is_empty());
        let seen = events.lock().unwrap();
        assert!(!seen.contains(&DownloadStatus::Verifying), "{seen:?}");
    }

    /// No md5 in the metadata, or an empty one: nothing to verify against,
    /// so the file completes on the size check alone.
    #[tokio::test]
    async fn missing_or_empty_md5_is_not_verified() {
        for md5 in [None, Some(String::new())] {
            let body = b"correct content".to_vec();
            let mock_server = MockServer::start().await;
            let (client, dir) = mount_body(&mock_server, &body).await;
            let mut file = test_file_meta("b.txt", body.len() as u64);
            file.md5 = md5.clone();

            let result = download_file(
                &client,
                "test-item",
                &file,
                dir.path(),
                &DownloadOpts::default(),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("md5 {md5:?}: {e}"));

            assert_eq!(result.status, DownloadStatus::Complete, "md5 {md5:?}");
            assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), body);
            assert!(!dir.path().join("b.txt.md5-mismatch").exists());
        }
    }

    /// `{identifier}_files.xml` records its own md5 before its final bytes
    /// exist, so the recorded md5 never matches; it is not verified.
    #[tokio::test]
    async fn files_xml_is_not_verified() {
        let body = b"<files>...</files>".to_vec();
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/test-item_files.xml"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta_with_md5("test-item_files.xml", body.len() as u64, WRONG_MD5);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(
            std::fs::read(dir.path().join("test-item_files.xml")).unwrap(),
            body
        );
        assert!(!dir.path().join("test-item_files.xml.md5-mismatch").exists());
    }

    /// A resume is verified over the whole file: the md5 is seeded from
    /// the bytes already in the `.part`, so a wrong prefix fails even when
    /// the server's tail is right, and a right prefix completes.
    #[tokio::test]
    async fn resumed_download_verifies_the_part_prefix() {
        let full = b"0123456789abcdef".to_vec();
        let on_disk = 6;
        for (prefix, ok) in [
            (full[..on_disk].to_vec(), true),
            (b"XXXXXX".to_vec(), false),
        ] {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/download/test-item/b.txt"))
                .and(wiremock::matchers::header(
                    "range",
                    format!("bytes={on_disk}-").as_str(),
                ))
                .respond_with(
                    ResponseTemplate::new(206)
                        .insert_header(
                            "content-range",
                            format!("bytes {on_disk}-{}/{}", full.len() - 1, full.len()).as_str(),
                        )
                        .set_body_bytes(full[on_disk..].to_vec()),
                )
                .mount(&mock_server)
                .await;
            let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("b.txt.part"), &prefix).unwrap();
            let file = test_file_meta_with_md5("b.txt", full.len() as u64, &md5_hex(&full));

            let result = download_file(
                &client,
                "test-item",
                &file,
                dir.path(),
                &DownloadOpts::default(),
                None,
            )
            .await;

            if ok {
                assert_eq!(result.unwrap().status, DownloadStatus::Complete);
                assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), full);
            } else {
                let err = result.unwrap_err();
                assert!(matches!(err, IaError::ChecksumMismatch { .. }), "{err:?}");
                assert!(!dir.path().join("b.txt").exists());
            }
        }
    }

    /// Something the rename cannot replace sits at the kept path (here a
    /// directory). The copy cannot be kept, so the `.part` is removed
    /// instead, the next attempt starts from byte 0, and the error says the
    /// copy could not be kept. The old `.part` must not survive, or every
    /// later run would re-hash the same bytes and fail the same way.
    #[tokio::test]
    async fn checksum_mismatch_with_a_directory_at_the_kept_path_removes_the_part() {
        let body = b"correct content".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let kept_path = dir.path().join("b.txt.md5-mismatch");
        std::fs::create_dir(&kept_path).unwrap();
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, WRONG_MD5);

        let err = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap_err();

        match &err {
            IaError::ChecksumMismatch { kept, .. } => assert_eq!(*kept, None),
            other => panic!("expected ChecksumMismatch, got {other:?}"),
        }
        assert!(err.to_string().contains("could not be kept"), "{err}");
        assert!(err.is_retryable());
        assert!(kept_path.is_dir(), "the directory is left alone");
        assert!(!dir.path().join("b.txt.part").exists());
        assert!(!dir.path().join("b.txt").exists());
    }

    /// A verified download with something unremovable at the kept path:
    /// the file is in place and Complete; the stale copy is a warning, not
    /// a failure.
    #[tokio::test]
    async fn verified_download_with_a_directory_at_the_kept_path_still_completes() {
        let body = b"correct content".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let kept_path = dir.path().join("b.txt.md5-mismatch");
        std::fs::create_dir(&kept_path).unwrap();
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, &md5_hex(&body));

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), body);
        assert!(!dir.path().join("b.txt.part").exists());
        assert!(kept_path.is_dir());
    }

    /// A planted symlink at the kept path is replaced by the rename, never
    /// written through.
    #[cfg(unix)]
    #[tokio::test]
    async fn checksum_mismatch_through_a_symlinked_kept_path_replaces_the_link() {
        let body = b"correct content".to_vec();
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_body(&mock_server, &body).await;
        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.bin");
        std::fs::write(&target, b"untouchable").unwrap();
        let kept_path = dir.path().join("b.txt.md5-mismatch");
        std::os::unix::fs::symlink(&target, &kept_path).unwrap();
        let file = test_file_meta_with_md5("b.txt", body.len() as u64, WRONG_MD5);

        let err = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(err, IaError::ChecksumMismatch { .. }), "{err:?}");
        let meta = std::fs::symlink_metadata(&kept_path).unwrap();
        assert!(
            meta.file_type().is_file(),
            "kept path is now a regular file"
        );
        assert_eq!(std::fs::read(&kept_path).unwrap(), body);
        assert_eq!(std::fs::read(&target).unwrap(), b"untouchable");
    }

    #[tokio::test]
    async fn checksum_pre_skip_emits_verifying_before_skipped() {
        // Pre-populate the destination with content matching the
        // server-reported md5, so should_skip_checksum fires.
        let body = b"already-downloaded content";
        let expected = md5_hex(body);

        let dir = tempfile::tempdir().unwrap();
        let item_dir = dir.path().join("test-item");
        std::fs::create_dir_all(&item_dir).unwrap();
        let target = item_dir.join("c.txt");
        std::fs::write(&target, body).unwrap();

        // Metadata fetch isn't hit because the skip-check short-circuits,
        // but the client still needs a valid base URL.
        let mock_server = MockServer::start().await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let file = test_file_meta_with_md5("c.txt", body.len() as u64, &expected);

        let events: Arc<std::sync::Mutex<Vec<DownloadStatus>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let cb: Arc<dyn Fn(DownloadProgress) + Send + Sync> = Arc::new(move |p| {
            if let Ok(mut v) = captured.lock() {
                v.push(p.status);
            }
        });

        let opts = DownloadOpts {
            checksum: true,
            ..Default::default()
        };
        let result = download_file(&client, "test-item", &file, &item_dir, &opts, Some(&*cb))
            .await
            .unwrap();

        assert!(matches!(result.status, DownloadStatus::Skipped(_)));

        let seen = events.lock().unwrap();
        let verifying_idx = seen.iter().position(|s| *s == DownloadStatus::Verifying);
        let skipped_idx = seen
            .iter()
            .position(|s| matches!(s, DownloadStatus::Skipped(_)));
        assert!(
            verifying_idx.is_some(),
            "Verifying event should fire before pre-skip MD5 hash: {seen:?}"
        );
        assert!(skipped_idx.is_some(), "Skipped event should fire: {seen:?}");
        assert!(
            verifying_idx < skipped_idx,
            "Verifying must precede Skipped: {seen:?}"
        );
    }

    /// A body-stream error mid-download (e.g. connection drop after headers)
    /// bypasses the middleware retry, which only inspects response status.
    /// The stream-level retry wrapper should catch the error, sleep briefly,
    /// and re-issue the request with `Range: bytes={bytes_downloaded}-`
    /// using the existing `.part` file.
    ///
    /// Simulated with a raw TCP listener because wiremock's hyper server
    /// refuses to send a response whose Content-Length doesn't match its
    /// body — the error surfaces as a pre-response connection drop rather
    /// than a mid-body drop. A raw listener lets us ship valid headers and
    /// then close the connection after a partial body.
    #[tokio::test]
    async fn stream_error_retries_with_range_and_completes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let full_body: Vec<u8> = (0..32u8).collect();
        let full_len = full_body.len() as u64;
        let chopped_at: u64 = 12;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_body = full_body.clone();

        let server_handle = tokio::spawn(async move {
            // Helper: read the HTTP request until "\r\n\r\n" to extract
            // interesting headers (we only care about presence of Range).
            async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
                let mut buf = vec![0u8; 4096];
                let mut acc = Vec::new();
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&buf[..n]);
                    if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8_lossy(&acc).to_string()
            }

            // Accept 1: full response headers promising 32 bytes, but close
            // the socket after sending only 12 bytes of body.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = read_request(&mut stream).await;
                let headers = format!(
                    "HTTP/1.1 200 OK\r\n\
                     content-length: {full_len}\r\n\
                     content-type: application/octet-stream\r\n\
                     accept-ranges: bytes\r\n\
                     connection: close\r\n\
                     \r\n"
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream
                    .write_all(&server_body[..chopped_at as usize])
                    .await
                    .unwrap();
                stream.flush().await.unwrap();
                drop(stream); // abrupt close mid-body
            }

            // Accept 2: Range request; honor it with 206 + remaining bytes.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_request(&mut stream).await;
                assert!(
                    req.to_ascii_lowercase()
                        .contains(&format!("range: bytes={chopped_at}-")),
                    "expected Range header on retry, got:\n{req}"
                );
                let remainder = &server_body[chopped_at as usize..];
                let headers = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     content-length: {}\r\n\
                     content-type: application/octet-stream\r\n\
                     content-range: bytes {chopped_at}-{end}/{full_len}\r\n\
                     connection: close\r\n\
                     \r\n",
                    remainder.len(),
                    end = full_len - 1,
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream.write_all(remainder).await.unwrap();
                stream.flush().await.unwrap();
            }
        });

        let mut config = crate::config::IaConfig::default();
        config.general.host = format!("127.0.0.1:{port}");
        config.general.secure = false;
        let client = IaClient::from_config(config).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let mut file = test_file_meta("data.bin", full_len);
        // md5 of bytes 0..32:
        //   python -c "import hashlib;print(hashlib.md5(bytes(range(32))).hexdigest())"
        file.md5 = Some("b4ffcb23737cec315a4a4d1aa2a620ce".to_string());

        let result = download_file(
            &client,
            "flaky-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .expect("download should succeed after retry");

        assert_eq!(result.bytes, full_len);
        let got = std::fs::read(dir.path().join("data.bin")).unwrap();
        assert_eq!(got, full_body, "final file should contain full body");

        server_handle.await.unwrap();
    }

    /// The Content-Range check must also cover the Range re-request that the
    /// body-stream retry sends. wiremock always sets a correct Content-Length,
    /// so the first response's mid-body drop needs the raw listener.
    #[tokio::test]
    async fn stream_retry_response_with_wrong_total_fails_permanently() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let full_body: Vec<u8> = (0..32u8).collect();
        let full_len = full_body.len() as u64;
        let chopped_at: u64 = 12;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_body = full_body.clone();

        let server_handle = tokio::spawn(async move {
            async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
                let mut buf = vec![0u8; 4096];
                let mut acc = Vec::new();
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&buf[..n]);
                    if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8_lossy(&acc).to_string()
            }

            // Accept 1: promise 32 bytes, send 12, close.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = read_request(&mut stream).await;
                let headers = format!(
                    "HTTP/1.1 200 OK\r\n\
                     content-length: {full_len}\r\n\
                     content-type: application/octet-stream\r\n\
                     accept-ranges: bytes\r\n\
                     connection: close\r\n\
                     \r\n"
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream
                    .write_all(&server_body[..chopped_at as usize])
                    .await
                    .unwrap();
                stream.flush().await.unwrap();
                drop(stream);
            }

            // Accept 2: the Range re-request. Answer 206 but claim the file
            // is 40 bytes long, not 32. The client may hang up without
            // reading the body, so write errors are ignored here.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_request(&mut stream).await;
                assert!(
                    req.to_ascii_lowercase()
                        .contains(&format!("range: bytes={chopped_at}-")),
                    "expected Range header on retry, got:\n{req}"
                );
                let remainder = &server_body[chopped_at as usize..];
                let headers = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     content-length: {}\r\n\
                     content-type: application/octet-stream\r\n\
                     content-range: bytes {chopped_at}-{end}/40\r\n\
                     connection: close\r\n\
                     \r\n",
                    remainder.len(),
                    end = full_len - 1,
                );
                let _ = stream.write_all(headers.as_bytes()).await;
                let _ = stream.write_all(remainder).await;
                let _ = stream.flush().await;
            }
        });

        let mut config = crate::config::IaConfig::default();
        config.general.host = format!("127.0.0.1:{port}");
        config.general.secure = false;
        let client = IaClient::from_config(config).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", full_len);

        let result = download_file(
            &client,
            "flaky-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match result {
            Err(IaError::ServerSizeMismatch {
                metadata_size,
                server_size,
                ..
            }) => {
                assert_eq!(metadata_size, 32);
                assert_eq!(server_size, 40);
            }
            other => panic!("expected ServerSizeMismatch, got {other:?}"),
        }
        // The first response's 12 bytes were flushed before the re-request;
        // nothing from the second response was written.
        let part = std::fs::read(dir.path().join("data.bin.part")).unwrap();
        assert_eq!(part, &full_body[..chopped_at as usize]);
        assert!(!dir.path().join("data.bin").exists());

        server_handle.await.unwrap();
    }

    /// The 416 mapping must also cover the Range re-request that the
    /// body-stream retry sends. The server here shrinks the file between
    /// the two requests: it promised 32 bytes, dropped after 12, and then
    /// answers the `Range: bytes=12-` re-request with 416 `bytes */12`.
    #[tokio::test]
    async fn stream_retry_response_416_fails_permanently() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let full_body: Vec<u8> = (0..32u8).collect();
        let full_len = full_body.len() as u64;
        let chopped_at: u64 = 12;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_body = full_body.clone();

        let server_handle = tokio::spawn(async move {
            async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
                let mut buf = vec![0u8; 4096];
                let mut acc = Vec::new();
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&buf[..n]);
                    if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8_lossy(&acc).to_string()
            }

            // Accept 1: promise 32 bytes, send 12, close.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = read_request(&mut stream).await;
                let headers = format!(
                    "HTTP/1.1 200 OK\r\n\
                     content-length: {full_len}\r\n\
                     content-type: application/octet-stream\r\n\
                     accept-ranges: bytes\r\n\
                     connection: close\r\n\
                     \r\n"
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream
                    .write_all(&server_body[..chopped_at as usize])
                    .await
                    .unwrap();
                stream.flush().await.unwrap();
                drop(stream);
            }

            // Accept 2: the Range re-request. Answer 416 and say the file is
            // only 12 bytes long.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_request(&mut stream).await;
                assert!(
                    req.to_ascii_lowercase()
                        .contains(&format!("range: bytes={chopped_at}-")),
                    "expected Range header on retry, got:\n{req}"
                );
                let headers = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\n\
                     content-length: 0\r\n\
                     content-range: bytes */{chopped_at}\r\n\
                     connection: close\r\n\
                     \r\n"
                );
                let _ = stream.write_all(headers.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });

        let mut config = crate::config::IaConfig::default();
        config.general.host = format!("127.0.0.1:{port}");
        config.general.secure = false;
        let client = IaClient::from_config(config).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", full_len);

        let result = download_file(
            &client,
            "flaky-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match result {
            Err(IaError::ServerSizeMismatch {
                metadata_size,
                server_size,
                ..
            }) => {
                assert_eq!(metadata_size, 32);
                assert_eq!(server_size, 12);
            }
            other => panic!("expected ServerSizeMismatch, got {other:?}"),
        }
        // The 12 bytes from the first response were flushed before the
        // re-request and stay on disk.
        let part = std::fs::read(dir.path().join("data.bin.part")).unwrap();
        assert_eq!(part, &full_body[..chopped_at as usize]);
        assert!(!dir.path().join("data.bin").exists());

        server_handle.await.unwrap();
    }

    /// The shortcut must also cover the Range re-request that the
    /// body-stream retry sends. The server here promises 33 bytes for a
    /// 32-byte file, sends all 32, and closes, so hyper raises a body-stream
    /// error after the last real byte arrived. The `Range: bytes=32-`
    /// re-request is answered 416 `bytes */32`: the .part on disk is the
    /// whole file, the rolling md5 already covers it, and the file is
    /// finished without a third connection.
    #[tokio::test]
    async fn stream_retry_response_416_at_full_length_completes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let full_body: Vec<u8> = (0..32u8).collect();
        let full_len = full_body.len() as u64;
        let promised_len = full_len + 1;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_body = full_body.clone();

        let server_handle = tokio::spawn(async move {
            async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
                let mut buf = vec![0u8; 4096];
                let mut acc = Vec::new();
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    acc.extend_from_slice(&buf[..n]);
                    if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8_lossy(&acc).to_string()
            }

            // Accept 1: promise 33 bytes, send the real 32, close.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = read_request(&mut stream).await;
                let headers = format!(
                    "HTTP/1.1 200 OK\r\n\
                     content-length: {promised_len}\r\n\
                     content-type: application/octet-stream\r\n\
                     accept-ranges: bytes\r\n\
                     connection: close\r\n\
                     \r\n"
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream.write_all(&server_body).await.unwrap();
                stream.flush().await.unwrap();
                drop(stream);
            }

            // Accept 2: the Range re-request from byte 32. The file is 32
            // bytes long, so that offset is past the end.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_request(&mut stream).await;
                assert!(
                    req.to_ascii_lowercase()
                        .contains(&format!("range: bytes={full_len}-")),
                    "expected Range header on retry, got:\n{req}"
                );
                let headers = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\n\
                     content-length: 0\r\n\
                     content-range: bytes */{full_len}\r\n\
                     connection: close\r\n\
                     \r\n"
                );
                let _ = stream.write_all(headers.as_bytes()).await;
                let _ = stream.flush().await;
            }

            // A third connection would mean the file was re-downloaded.
            let third =
                tokio::time::timeout(std::time::Duration::from_millis(500), listener.accept())
                    .await;
            assert!(third.is_err(), "unexpected third connection");
        });

        let mut config = crate::config::IaConfig::default();
        config.general.host = format!("127.0.0.1:{port}");
        config.general.secure = false;
        let client = IaClient::from_config(config).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let mut file = test_file_meta("data.bin", full_len);
        // md5 of bytes 0..32, as in stream_error_retries_with_range_and_completes.
        file.md5 = Some("b4ffcb23737cec315a4a4d1aa2a620ce".to_string());

        let result = download_file(
            &client,
            "flaky-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, full_len);
        assert_eq!(
            std::fs::read(dir.path().join("data.bin")).unwrap(),
            full_body
        );
        assert!(!dir.path().join("data.bin.part").exists());

        server_handle.await.unwrap();
    }

    // -- stall detection (#11) --
    //
    // Drip-feeding servers on a raw TcpListener, in real time with the
    // window and grace shrunk through `stall::PolicyOverride` (window 2 s,
    // grace 1 s) so each stall costs about a second of wall time. tokio's
    // paused clock cannot be used: its auto-advance runs reqwest's connect
    // timeout out before a real TCP connect completes. The 60 s read timeout
    // on the transport stays real, which is what the silent-stream test
    // relies on to show the detector fired first.

    type ConnHandler = Box<
        dyn FnOnce(tokio::net::TcpStream, String) -> futures::future::BoxFuture<'static, ()> + Send,
    >;

    #[derive(Debug)]
    struct ConnRecord {
        request: String,
        accepted_at: tokio::time::Instant,
        finished_at: tokio::time::Instant,
    }

    impl ConnRecord {
        fn range_offset(&self) -> Option<u64> {
            range_offset_of(&self.request)
        }
    }

    /// The `N` of a `Range: bytes=N-` header in a request head.
    fn range_offset_of(request: &str) -> Option<u64> {
        request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.trim().eq_ignore_ascii_case("range") {
                return None;
            }
            value
                .trim()
                .strip_prefix("bytes=")?
                .strip_suffix('-')?
                .parse()
                .ok()
        })
    }

    async fn read_request_head(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 4096];
        let mut acc = Vec::new();
        loop {
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&buf[..n]);
            if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&acc).to_string()
    }

    /// Serve `handlers` in order, one per connection, then make sure no
    /// further connection arrives within `quiet_for`. The task's result is
    /// one record per connection: the request head and when the handler
    /// started and finished.
    async fn spawn_script_server(
        handlers: Vec<ConnHandler>,
        quiet_for: Duration,
    ) -> (IaClient, tokio::task::JoinHandle<Vec<ConnRecord>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected = handlers.len();
        let handle = tokio::spawn(async move {
            let mut records = Vec::new();
            for handler in handlers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let accepted_at = tokio::time::Instant::now();
                let request = read_request_head(&mut stream).await;
                handler(stream, request.clone()).await;
                records.push(ConnRecord {
                    request,
                    accepted_at,
                    finished_at: tokio::time::Instant::now(),
                });
            }
            // Any further connection within `quiet_for` is a bug in the
            // client: a re-request or a retry that should not have happened.
            let extra = tokio::time::timeout(quiet_for, listener.accept()).await;
            assert!(
                extra.is_err(),
                "a connection arrived after the {expected} scripted ones"
            );
            records
        });
        let mut config = crate::config::IaConfig::default();
        config.general.host = format!("127.0.0.1:{port}");
        config.general.secure = false;
        (IaClient::from_config(config).unwrap(), handle)
    }

    /// Write a 200 (no Range in the request) or a 206 from the requested
    /// offset, promising `promised_total - offset` body bytes. Returns the
    /// offset. `promised_total` may exceed the real length to make the
    /// client see a chopped stream as an error.
    async fn send_head(
        stream: &mut tokio::net::TcpStream,
        request: &str,
        promised_total: u64,
    ) -> u64 {
        use tokio::io::AsyncWriteExt;
        let offset = range_offset_of(request);
        let head = match offset {
            Some(offset) => format!(
                "HTTP/1.1 206 Partial Content\r\n\
                 content-length: {}\r\n\
                 content-range: bytes {offset}-{}/{promised_total}\r\n\
                 content-type: application/octet-stream\r\n\
                 connection: close\r\n\
                 \r\n",
                promised_total - offset,
                promised_total - 1,
            ),
            None => format!(
                "HTTP/1.1 200 OK\r\n\
                 content-length: {promised_total}\r\n\
                 content-type: application/octet-stream\r\n\
                 accept-ranges: bytes\r\n\
                 connection: close\r\n\
                 \r\n"
            ),
        };
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        offset.unwrap_or(0)
    }

    async fn send_all(stream: &mut tokio::net::TcpStream, bytes: &[u8]) {
        use tokio::io::AsyncWriteExt;
        let _ = stream.write_all(bytes).await;
        let _ = stream.flush().await;
    }

    /// Write `step` bytes every `every` until the client goes away or the
    /// bytes run out. Returns how many bytes were written.
    async fn drip(
        stream: tokio::net::TcpStream,
        bytes: &[u8],
        step: usize,
        every: Duration,
    ) -> usize {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut rd, mut wr) = stream.into_split();
        let mut sink = [0u8; 64];
        let mut written = 0;
        while written < bytes.len() {
            tokio::select! {
                _ = tokio::time::sleep(every) => {
                    let end = (written + step).min(bytes.len());
                    if wr.write_all(&bytes[written..end]).await.is_err()
                        || wr.flush().await.is_err()
                    {
                        break;
                    }
                    written = end;
                }
                closed = rd.read(&mut sink) => {
                    if matches!(closed, Ok(0) | Err(_)) {
                        break;
                    }
                }
            }
        }
        written
    }

    /// Block until the client closes the connection or `max` passes.
    async fn wait_for_close(stream: &mut tokio::net::TcpStream, max: Duration) {
        use tokio::io::AsyncReadExt;
        let mut sink = [0u8; 64];
        let _ = tokio::time::timeout(max, stream.read(&mut sink)).await;
    }

    /// A connection that drips `body` one byte every `every` from the
    /// requested offset: below any sane floor, so the client must abandon
    /// it.
    fn dripping(body: Vec<u8>, every: Duration) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                let offset = send_head(&mut stream, &request, body.len() as u64).await as usize;
                drip(stream, &body[offset..], 1, every).await;
            })
        })
    }

    /// A connection that serves the rest of `body` at once.
    fn serving(body: Vec<u8>) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                let offset = send_head(&mut stream, &request, body.len() as u64).await as usize;
                send_all(&mut stream, &body[offset..]).await;
            })
        })
    }

    /// A connection that sends the head and nothing else until the client
    /// hangs up (or `max` passes).
    fn silent(total: u64, max: Duration) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                send_head(&mut stream, &request, total).await;
                wait_for_close(&mut stream, max).await;
            })
        })
    }

    /// A connection that sends the head, waits `pause`, then serves the rest
    /// of `body` at once.
    fn pausing_then_serving(body: Vec<u8>, pause: Duration) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                let offset = send_head(&mut stream, &request, body.len() as u64).await as usize;
                tokio::time::sleep(pause).await;
                send_all(&mut stream, &body[offset..]).await;
            })
        })
    }

    /// A connection that promises the rest of `body`, sends `chunk` bytes
    /// of it, and closes: a body-stream error on the client.
    fn chopping(body: Vec<u8>, chunk: usize) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                let offset = send_head(&mut stream, &request, body.len() as u64).await as usize;
                let end = (offset + chunk).min(body.len());
                send_all(&mut stream, &body[offset..end]).await;
            })
        })
    }

    fn stall_body() -> Vec<u8> {
        (0..64 * 1024u32).map(|i| (i % 251) as u8).collect()
    }

    const TEST_WINDOW: Duration = Duration::from_secs(2);
    const TEST_GRACE: Duration = Duration::from_secs(1);
    /// One byte this often is far below any floor.
    const DRIP: Duration = Duration::from_millis(250);
    const FLOOR: u64 = 10 * 1024;

    fn shrink_policy() -> stall::PolicyOverride {
        stall::PolicyOverride::new(TEST_WINDOW, TEST_GRACE)
    }

    fn stall_opts(min_speed: u64, retries: usize) -> DownloadOpts {
        DownloadOpts {
            min_speed,
            retries,
            ..Default::default()
        }
    }

    /// Real time. A hung download fails the test instead of the suite.
    const STALL_TEST_LIMIT: Duration = Duration::from_secs(60);

    async fn run_download(
        client: &IaClient,
        file: &FileMetadata,
        dir: &Path,
        opts: &DownloadOpts,
    ) -> Result<FileDownloadResult> {
        tokio::time::timeout(
            STALL_TEST_LIMIT,
            download_file(client, "slow-item", file, dir, opts, None),
        )
        .await
        .expect("download_file hung past the time limit")
    }

    #[tokio::test]
    async fn drip_feed_stalls_then_resumes_with_range() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![dripping(body.clone(), DRIP), serving(body.clone())],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", body.len() as u64);

        let result = run_download(&client, &file, dir.path(), &stall_opts(FLOOR, 5))
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        assert!(!dir.path().join("data.bin.part").exists());

        let records = server.await.unwrap();
        assert_eq!(records.len(), 2, "{records:#?}");
        assert_eq!(records[0].range_offset(), None);
        // The re-request resumed from the dripped bytes: a handful during
        // the grace, give or take the byte in flight when the stream was
        // abandoned. The final file proves no byte was lost or doubled.
        let resumed_from = records[1]
            .range_offset()
            .expect("second request carried Range");
        assert!(
            (1..=12).contains(&resumed_from),
            "resumed from {resumed_from}"
        );
    }

    #[tokio::test]
    async fn silent_stream_stalls_at_the_end_of_grace() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![
                silent(body.len() as u64, Duration::from_secs(30)),
                serving(body.clone()),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", body.len() as u64);

        let result = run_download(&client, &file, dir.path(), &stall_opts(FLOOR, 5))
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);

        let records = server.await.unwrap();
        assert_eq!(records.len(), 2, "{records:#?}");
        // No chunk ever arrived, so only the once-a-second check could have
        // noticed. It fired at the end of the grace, far inside the
        // transport's 60 s read timeout.
        let held_for = records[0].finished_at - records[0].accepted_at;
        assert!(
            (TEST_GRACE..Duration::from_secs(10)).contains(&held_for),
            "first connection held for {held_for:?}"
        );
        assert_eq!(records[1].range_offset(), Some(0));
    }

    #[tokio::test]
    async fn stall_budget_is_separate_from_stream_error_budget() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![
                dripping(body.clone(), DRIP),
                chopping(body.clone(), 1000),
                serving(body.clone()),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", body.len() as u64);

        // One stall allowed. The stall uses it; the chopped stream that
        // follows is a body-stream error on its own budget of three.
        let result = run_download(&client, &file, dir.path(), &stall_opts(FLOOR, 1))
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        let records = server.await.unwrap();
        assert_eq!(records.len(), 3, "{records:#?}");
        let second = records[1].range_offset().unwrap();
        let third = records[2].range_offset().unwrap();
        assert_eq!(third, second + 1000, "{records:#?}");
    }

    #[tokio::test]
    async fn spent_stall_budget_fails_permanently() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![
                dripping(body.clone(), DRIP),
                dripping(body.clone(), DRIP),
                dripping(body.clone(), DRIP),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", body.len() as u64);

        let result = run_download(&client, &file, dir.path(), &stall_opts(FLOOR, 2)).await;

        let err = result.expect_err("every stream dripped");
        match &err {
            IaError::DownloadStalled {
                file: name,
                min_bytes_per_sec,
                window_secs,
                stalls,
                observed_bytes_per_sec,
            } => {
                assert_eq!(name, "data.bin");
                assert_eq!(*min_bytes_per_sec, FLOOR);
                assert_eq!(*window_secs, TEST_WINDOW.as_secs());
                // Three streams stalled; the first two were re-requested.
                assert_eq!(*stalls, 3);
                assert!(*observed_bytes_per_sec < FLOOR);
            }
            other => panic!("expected DownloadStalled, got {other:?}"),
        }
        assert!(!err.is_retryable());
        // Every dripped byte is on disk for a later resume.
        let part = std::fs::read(dir.path().join("data.bin.part")).unwrap();
        assert!(!part.is_empty());
        assert_eq!(&body[..part.len()], &part[..]);
        assert!(!dir.path().join("data.bin").exists());
        let records = server.await.unwrap();
        assert_eq!(records.len(), 3, "{records:#?}");
    }

    #[tokio::test]
    async fn min_speed_zero_disables_detection() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![pausing_then_serving(
                body.clone(),
                Duration::from_millis(2500),
            )],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", body.len() as u64);

        // 2.5 s of silence after the head is past the grace and the window,
        // but with the check off only the 60 s read timeout could end the
        // stream, and it does not get there.
        let result = run_download(&client, &file, dir.path(), &stall_opts(0, 5))
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn grace_restarts_on_each_stream() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![
                dripping(body.clone(), DRIP),
                pausing_then_serving(body.clone(), Duration::from_millis(600)),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", body.len() as u64);

        // The second stream is silent for 600 ms. Judged by the first
        // stream's clock it would be well past the grace with nothing in the
        // window; on its own clock it is still inside the grace when the
        // body arrives.
        let result = run_download(&client, &file, dir.path(), &stall_opts(FLOOR, 5))
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn stall_keeps_rolling_md5_correct() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![dripping(body.clone(), DRIP), serving(body.clone())],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta_with_md5("data.bin", body.len() as u64, &md5_hex(&body));
        let opts = DownloadOpts {
            ..stall_opts(FLOOR, 5)
        };

        let result = run_download(&client, &file, dir.path(), &opts)
            .await
            .unwrap();

        // The hasher saw the dripped bytes and then the resumed stream; a
        // reset at the re-request would fail the compare.
        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn stalled_file_is_not_retried_by_the_outer_loop() {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};
        let _policy = shrink_policy();
        let body = stall_body();
        // The outer loop's first retry wait is random, up to 1 s (the
        // standard schedule, see crate::retry); a wrongful retry would
        // connect again well within the 3 s quiet period.
        let (client, server) = spawn_script_server(
            vec![dripping(body.clone(), DRIP), dripping(body.clone(), DRIP)],
            Duration::from_secs(3),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let item = ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single("slow-item".to_string())),
                ..Default::default()
            },
            files: vec![test_file_meta("data.bin", body.len() as u64)],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        };
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..stall_opts(FLOOR, 1)
        };

        // retries = 1 is one stall re-request. The permanent error that
        // follows must not earn the file a fresh attempt from the top,
        // which would be two more dripping connections.
        let result = tokio::time::timeout(
            STALL_TEST_LIMIT,
            download_item_with_metadata(
                &client,
                "slow-item",
                &item,
                &opts,
                Arc::new(Semaphore::new(1)),
                None,
            ),
        )
        .await
        .expect("download hung past the time limit")
        .unwrap();

        assert_eq!(result.files_failed, 1, "{result:?}");
        assert_eq!(result.files_downloaded, 0);
        let failed = &result.results[0];
        match &failed.status {
            DownloadStatus::Failed(msg) => assert!(msg.contains("stalled 2 times"), "{msg}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(server.await.unwrap().len(), 2);
    }

    /// A connection that answers a Range request with 416 and the given
    /// total, as the server does when the offset is at the end of the file.
    fn range_not_satisfiable_at(total: u64) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                use tokio::io::AsyncWriteExt;
                assert!(
                    range_offset_of(&request).is_some(),
                    "expected a Range request, got:\n{request}"
                );
                let head = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\n\
                     content-length: 0\r\n\
                     content-range: bytes */{total}\r\n\
                     connection: close\r\n\
                     \r\n"
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.flush().await;
            })
        })
    }

    /// A connection that promises one byte more than it has, serves the
    /// whole body at once, and then goes quiet: the client has every byte
    /// but the stream never ends.
    fn serving_then_hanging(body: Vec<u8>, max: Duration) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                let offset = send_head(&mut stream, &request, body.len() as u64 + 1).await as usize;
                send_all(&mut stream, &body[offset..]).await;
                wait_for_close(&mut stream, max).await;
            })
        })
    }

    #[test]
    fn default_min_speed_is_ten_kib_per_second() {
        assert_eq!(DownloadOpts::default().min_speed, 10 * 1024);
    }

    #[tokio::test]
    async fn retries_zero_fails_on_the_first_stall() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) =
            spawn_script_server(vec![dripping(body.clone(), DRIP)], Duration::ZERO).await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", body.len() as u64);

        let err = run_download(&client, &file, dir.path(), &stall_opts(FLOOR, 0))
            .await
            .expect_err("the only stream dripped");

        match &err {
            IaError::DownloadStalled { stalls, .. } => assert_eq!(*stalls, 1),
            other => panic!("expected DownloadStalled, got {other:?}"),
        }
        assert!(err.to_string().contains("stalled 1 time:"), "{err}");
        assert!(dir.path().join("data.bin.part").exists());
        assert_eq!(server.await.unwrap().len(), 1);
    }

    /// The stream delivered every byte and then stalled before ending. The
    /// Range re-request from the end of the file draws a 416 at the
    /// metadata size, and the shared tail finishes the .part in place.
    #[tokio::test]
    async fn stall_after_the_last_byte_finishes_through_416() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![
                serving_then_hanging(body.clone(), Duration::from_secs(30)),
                range_not_satisfiable_at(body.len() as u64),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta_with_md5("data.bin", body.len() as u64, &md5_hex(&body));
        let opts = DownloadOpts {
            ..stall_opts(FLOOR, 5)
        };

        let result = run_download(&client, &file, dir.path(), &opts)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, body.len() as u64);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        assert!(!dir.path().join("data.bin.part").exists());
        let records = server.await.unwrap();
        assert_eq!(records.len(), 2, "{records:#?}");
        assert_eq!(records[1].range_offset(), Some(body.len() as u64));
    }

    /// A stall part way through a resumed download: the hasher was seeded
    /// from the existing .part, rolled over the dripped bytes, and rolls on
    /// over the second resume. The final md5 must still match.
    #[tokio::test]
    async fn stall_during_resumed_download_keeps_seeded_md5() {
        let _policy = shrink_policy();
        let body = stall_body();
        let (client, server) = spawn_script_server(
            vec![dripping(body.clone(), DRIP), serving(body.clone())],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let on_disk = 10 * 1024;
        std::fs::write(dir.path().join("data.bin.part"), &body[..on_disk]).unwrap();
        let file = test_file_meta_with_md5("data.bin", body.len() as u64, &md5_hex(&body));
        let opts = DownloadOpts {
            ..stall_opts(FLOOR, 5)
        };

        let result = run_download(&client, &file, dir.path(), &opts)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        let records = server.await.unwrap();
        assert_eq!(records.len(), 2, "{records:#?}");
        assert_eq!(records[0].range_offset(), Some(on_disk as u64));
        let resumed = records[1].range_offset().unwrap();
        assert!(
            resumed > on_disk as u64 && resumed <= on_disk as u64 + 12,
            "{resumed}"
        );
    }

    // -- 416 shortcut corner cases (#12 follow-up, PR #27 audit) --

    /// `.part` length equals the server total but the metadata disagrees:
    /// the disagreement wins, as on a 206, and nothing is touched.
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_with_different_total_keeps_part() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 30, Some("bytes */30")).await;
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match result {
            Err(IaError::ServerSizeMismatch {
                metadata_size,
                server_size,
                ..
            }) => {
                assert_eq!(metadata_size, 32);
                assert_eq!(server_size, 30);
            }
            other => panic!("expected ServerSizeMismatch, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(dir.path().join("disk.img.part"))
                .unwrap()
                .len(),
            30
        );
        assert!(!dir.path().join("disk.img").exists());
    }

    /// A 416 for an offset inside the file violates the protocol (the range
    /// was satisfiable). The `.part` is not trusted: it is removed and the
    /// download restarts from zero.
    #[tokio::test]
    async fn range_not_satisfiable_before_part_length_deletes_part_and_restarts() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 20, Some("bytes */32")).await;
        let full = vec![b'F'; 32];
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(full.clone()))
            .mount(&mock_server)
            .await;
        let file = test_file_meta("disk.img", 32);

        let first = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match &first {
            Err(IaError::ResumeFailed { reason, .. }) => {
                assert!(
                    reason.contains("416 to a resume from byte 20 of its 32-byte copy")
                        && reason.contains("refused to resume it although it is shorter")
                        && reason.contains("was removed")
                        && !reason.contains("restarts"),
                    "{reason}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert!(first.unwrap_err().is_retryable());
        assert!(!dir.path().join("disk.img.part").exists());

        let second = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(second.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("disk.img")).unwrap(), full);
    }

    /// `_files.xml` has no trustworthy metadata size, so even a `.part` at
    /// the server's length is not finished in place (the literal reading of
    /// "all three agree"). It is removed and the download restarts.
    #[tokio::test]
    async fn range_not_satisfiable_on_files_xml_at_part_length_restarts() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "test-item_files.xml", 30, Some("bytes */30")).await;
        let file = test_file_meta("test-item_files.xml", 100);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match &result {
            Err(IaError::ResumeFailed { reason, .. }) => {
                assert!(
                    reason.contains("416 to a resume from byte 30 of its 30-byte copy")
                        && reason.contains("has no size that can confirm it")
                        && reason.contains("was removed")
                        && !reason.contains("restarts"),
                    "{reason}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert!(result.unwrap_err().is_retryable());
        assert!(!dir.path().join("test-item_files.xml.part").exists());
        assert!(!dir.path().join("test-item_files.xml").exists());
    }

    /// An empty file whose empty `.part` draws `416 bytes */0`: zero, zero
    /// and zero agree, and the empty file is finished, md5 and all.
    #[tokio::test]
    async fn range_not_satisfiable_at_zero_length_completes_empty_file() {
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_resume_416(&mock_server, "empty.txt", 0, Some("bytes */0")).await;
        let file = test_file_meta_with_md5("empty.txt", 0, &md5_hex(b""));
        let opts = DownloadOpts::default();

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, 0);
        assert_eq!(std::fs::read(dir.path().join("empty.txt")).unwrap(), b"");
        assert!(!dir.path().join("empty.txt.part").exists());
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 1);
    }

    /// A 416 may carry Last-Modified. It is preferred over the metadata
    /// mtime, exactly as on a 200 or 206.
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_uses_last_modified_from_the_416() {
        use wiremock::matchers::header_exists;
        let mock_server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("disk.img.part"), vec![b'A'; 32]).unwrap();
        let server_mtime = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .and(header_exists("Range"))
            .respond_with(
                ResponseTemplate::new(416)
                    .insert_header("Content-Range", "bytes */32")
                    .insert_header(
                        "Last-Modified",
                        httpdate::fmt_http_date(server_mtime).as_str(),
                    ),
            )
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        // Metadata says 1700000000; the header must win.
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        let mtime = std::fs::metadata(dir.path().join("disk.img"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(mtime, server_mtime);
    }

    /// A file with no md5 in metadata: nothing to compare, so the `.part`
    /// is not read back. The only events are Starting and Complete; in
    /// particular no Downloading, since nothing streamed.
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_without_md5_skips_hashing() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 32, Some("bytes */32")).await;
        let mut file = test_file_meta("disk.img", 32);
        file.md5 = None;
        let events: Arc<std::sync::Mutex<Vec<DownloadStatus>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let cb: Arc<dyn Fn(DownloadProgress) + Send + Sync> = Arc::new(move |p| {
            if let Ok(mut v) = captured.lock() {
                v.push(p.status);
            }
        });
        let opts = DownloadOpts::default();

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, Some(&*cb))
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(
            std::fs::read(dir.path().join("disk.img")).unwrap(),
            vec![b'A'; 32]
        );
        let seen = events.lock().unwrap();
        assert_eq!(
            *seen,
            vec![DownloadStatus::Starting, DownloadStatus::Complete],
            "{seen:?}"
        );
    }

    /// The shortcut's Complete is an ordinary completion to the item loop:
    /// it counts as downloaded with its byte count, after one request.
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_counts_as_downloaded_in_item_result() {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};
        use wiremock::matchers::header_exists;

        let mock_server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let item_dir = dir.path().join("done-item");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::write(item_dir.join("disk.img.part"), vec![b'A'; 32]).unwrap();
        Mock::given(method("GET"))
            .and(path("/download/done-item/disk.img"))
            .and(header_exists("Range"))
            .respond_with(ResponseTemplate::new(416).insert_header("Content-Range", "bytes */32"))
            .expect(1)
            .mount(&mock_server)
            .await;
        let item = ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single("done-item".to_string())),
                ..Default::default()
            },
            files: vec![test_file_meta("disk.img", 32)],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        };
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };

        let result = download_item_with_metadata(
            &client,
            "done-item",
            &item,
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.files_downloaded, 1, "{result:?}");
        assert_eq!(result.files_failed, 0);
        assert_eq!(result.files_skipped, 0);
        assert_eq!(result.bytes_total, 32);
        assert_eq!(
            std::fs::read(item_dir.join("disk.img")).unwrap(),
            vec![b'A'; 32]
        );
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 1);
    }

    /// Mid-stream 416 at full length on a resumed download: the hasher was
    /// seeded from the existing `.part`, rolled over the streamed bytes, and
    /// the 416 confirms the file is whole. An unseeded hasher would give the
    /// md5 of bytes 12..32 and fail the compare.
    #[tokio::test]
    async fn stream_retry_response_416_at_full_length_completes_resumed_download() {
        let body: Vec<u8> = (0..32u8).collect();
        let on_disk = 12usize;
        let body_for_handler = body.clone();
        // 206 from byte 12 that promises 21 bytes but sends 20 and closes:
        // the client has all 32 bytes and a body-stream error.
        let over_promising: ConnHandler = Box::new(move |mut stream, request| {
            Box::pin(async move {
                use tokio::io::AsyncWriteExt;
                assert_eq!(range_offset_of(&request), Some(on_disk as u64), "{request}");
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     content-length: {}\r\n\
                     content-range: bytes {on_disk}-31/32\r\n\
                     content-type: application/octet-stream\r\n\
                     connection: close\r\n\
                     \r\n",
                    32 - on_disk + 1
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                send_all(&mut stream, &body_for_handler[on_disk..]).await;
            })
        });
        let (client, server) = spawn_script_server(
            vec![over_promising, range_not_satisfiable_at(32)],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data.bin.part"), &body[..on_disk]).unwrap();
        let mut file = test_file_meta("data.bin", 32);
        file.md5 = Some("b4ffcb23737cec315a4a4d1aa2a620ce".to_string());
        let opts = DownloadOpts::default();

        let result = run_download(&client, &file, dir.path(), &opts)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, 32);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        assert!(!dir.path().join("data.bin.part").exists());
        let records = server.await.unwrap();
        assert_eq!(records.len(), 2, "{records:#?}");
        assert_eq!(records[1].range_offset(), Some(32));
    }

    /// Mid-stream 416 at full length for a file with no md5: nothing to
    /// hash, the `.part` is simply renamed.
    #[tokio::test]
    async fn stream_retry_response_416_at_full_length_completes_without_md5() {
        let body: Vec<u8> = (0..32u8).collect();
        let body_for_handler = body.clone();
        let over_promising: ConnHandler = Box::new(move |mut stream, request| {
            Box::pin(async move {
                send_head(&mut stream, &request, 33).await;
                send_all(&mut stream, &body_for_handler).await;
            })
        });
        let (client, server) = spawn_script_server(
            vec![over_promising, range_not_satisfiable_at(32)],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", 32);

        let result = run_download(&client, &file, dir.path(), &DownloadOpts::default())
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        assert_eq!(server.await.unwrap().len(), 2);
    }

    /// The server sent more bytes than the metadata size (within the 10%
    /// mid-stream tolerance) and then dropped. The Range re-request from
    /// byte 35 draws `416 bytes */32`: total and metadata agree, the `.part`
    /// is longer than both, so it is removed and the download restarts.
    #[tokio::test]
    async fn stream_retry_response_416_past_metadata_size_deletes_part_and_restarts() {
        let sent: Vec<u8> = (0..35u8).collect();
        let sent_for_handler = sent.clone();
        let over_long: ConnHandler = Box::new(move |mut stream, request| {
            Box::pin(async move {
                send_head(&mut stream, &request, 40).await;
                send_all(&mut stream, &sent_for_handler).await;
            })
        });
        let (client, server) = spawn_script_server(
            vec![over_long, range_not_satisfiable_at(32)],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", 32);

        let result = run_download(&client, &file, dir.path(), &DownloadOpts::default()).await;

        match &result {
            Err(IaError::ResumeFailed { reason, .. }) => {
                assert!(
                    reason.contains("416 to a resume from byte 35 of its 32-byte copy")
                        && reason.contains("longer than the file")
                        && reason.contains("was removed")
                        && !reason.contains("restarts"),
                    "{reason}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert!(result.unwrap_err().is_retryable());
        assert!(!dir.path().join("data.bin.part").exists());
        assert!(!dir.path().join("data.bin").exists());
        let records = server.await.unwrap();
        assert_eq!(records.len(), 2, "{records:#?}");
        assert_eq!(records[1].range_offset(), Some(35));
    }

    // -- 416 shortcut corner cases, second round (reviewer findings) --

    /// A 200 or 206 head carrying extra raw header lines.
    async fn send_head_with(
        stream: &mut tokio::net::TcpStream,
        request: &str,
        promised_total: u64,
        extra_headers: &str,
    ) -> u64 {
        use tokio::io::AsyncWriteExt;
        let offset = range_offset_of(request);
        let head = match offset {
            Some(offset) => format!(
                "HTTP/1.1 206 Partial Content\r\n\
                 content-length: {}\r\n\
                 content-range: bytes {offset}-{}/{promised_total}\r\n\
                 {extra_headers}\
                 connection: close\r\n\
                 \r\n",
                promised_total - offset,
                promised_total - 1,
            ),
            None => format!(
                "HTTP/1.1 200 OK\r\n\
                 content-length: {promised_total}\r\n\
                 accept-ranges: bytes\r\n\
                 {extra_headers}\
                 connection: close\r\n\
                 \r\n"
            ),
        };
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        offset.unwrap_or(0)
    }

    /// A 416 with the given total and extra raw header lines.
    fn range_not_satisfiable_with(total: u64, extra_headers: &'static str) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                use tokio::io::AsyncWriteExt;
                assert!(range_offset_of(&request).is_some(), "{request}");
                let head = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\n\
                     content-length: 0\r\n\
                     content-range: bytes */{total}\r\n\
                     {extra_headers}\
                     connection: close\r\n\
                     \r\n"
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.flush().await;
            })
        })
    }

    /// Promise one byte more than `body`, send `body` from the requested
    /// offset, close: the client has every byte and a stream error.
    fn over_promising(body: Vec<u8>, extra_headers: &'static str) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                let offset =
                    send_head_with(&mut stream, &request, body.len() as u64 + 1, extra_headers)
                        .await as usize;
                send_all(&mut stream, &body[offset..]).await;
            })
        })
    }

    fn http_date(secs: u64) -> String {
        httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(secs))
    }

    fn mtime_secs(path: &Path) -> u64 {
        std::fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// `--no-timestamps` leaves the renamed file with the `.part`'s own
    /// mtime, ignoring both the 416's Last-Modified and the metadata mtime.
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_honors_no_timestamps() {
        use wiremock::matchers::header_exists;
        let mock_server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let part_path = dir.path().join("disk.img.part");
        std::fs::write(&part_path, vec![b'A'; 32]).unwrap();
        filetime::set_file_mtime(
            &part_path,
            filetime::FileTime::from_unix_time(1_500_000_000, 0),
        )
        .unwrap();
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .and(header_exists("Range"))
            .respond_with(
                ResponseTemplate::new(416)
                    .insert_header("Content-Range", "bytes */32")
                    .insert_header("Last-Modified", http_date(1_600_000_000).as_str()),
            )
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let file = test_file_meta("disk.img", 32); // metadata mtime 1700000000
        let opts = DownloadOpts {
            no_timestamps: true,
            ..Default::default()
        };

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(mtime_secs(&dir.path().join("disk.img")), 1_500_000_000);
    }

    /// --no-verify on the 416 shortcut: the `.part` is not read back (no
    /// Verifying event) and a wrong md5 does not stop the rename.
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_without_verify_skips_hashing() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 32, Some("bytes */32")).await;
        let file = test_file_meta_with_md5("disk.img", 32, WRONG_MD5);
        let events: Arc<std::sync::Mutex<Vec<DownloadStatus>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let cb: Arc<dyn Fn(DownloadProgress) + Send + Sync> = Arc::new(move |p| {
            if let Ok(mut v) = captured.lock() {
                v.push(p.status);
            }
        });

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &no_verify_opts(),
            Some(&*cb),
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(
            std::fs::read(dir.path().join("disk.img")).unwrap(),
            vec![b'A'; 32]
        );
        assert!(!dir.path().join("disk.img.md5-mismatch").exists());
        let seen = events.lock().unwrap();
        assert!(!seen.contains(&DownloadStatus::Verifying), "{seen:?}");
    }

    /// --no-verify on a resume: the `.part` prefix is not read back (no
    /// Verifying event), so a wrong prefix is not noticed.
    #[tokio::test]
    async fn resumed_download_without_verify_does_not_read_the_part() {
        let full = b"0123456789abcdef".to_vec();
        let on_disk = 6;
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/b.txt"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header(
                        "content-range",
                        format!("bytes {on_disk}-{}/{}", full.len() - 1, full.len()).as_str(),
                    )
                    .set_body_bytes(full[on_disk..].to_vec()),
            )
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.txt.part"), b"XXXXXX").unwrap();
        let file = test_file_meta_with_md5("b.txt", full.len() as u64, &md5_hex(&full));
        let events: Arc<std::sync::Mutex<Vec<DownloadStatus>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let cb: Arc<dyn Fn(DownloadProgress) + Send + Sync> = Arc::new(move |p| {
            if let Ok(mut v) = captured.lock() {
                v.push(p.status);
            }
        });

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &no_verify_opts(),
            Some(&*cb),
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        let mut expected = b"XXXXXX".to_vec();
        expected.extend_from_slice(&full[on_disk..]);
        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), expected);
        let seen = events.lock().unwrap();
        assert!(!seen.contains(&DownloadStatus::Verifying), "{seen:?}");
    }

    /// Every progress payload on the shortcut with verification and an md5:
    /// Starting at the resume offset, Verifying while the `.part` is hashed
    /// (from zero), Verifying again before the rename, Complete. No
    /// Downloading, since nothing streamed.
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_progress_payloads() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 32, Some("bytes */32")).await;
        let file = test_file_meta_with_md5("disk.img", 32, &md5_hex(&[b'A'; 32]));
        let events: Arc<std::sync::Mutex<Vec<(DownloadStatus, u64, Option<u64>)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let cb: Arc<dyn Fn(DownloadProgress) + Send + Sync> = Arc::new(move |p| {
            if let Ok(mut v) = captured.lock() {
                assert_eq!(p.identifier, "test-item");
                assert_eq!(p.file_name, "disk.img");
                v.push((p.status, p.bytes_downloaded, p.total_bytes));
            }
        });
        let opts = DownloadOpts::default();

        download_file(&client, "test-item", &file, dir.path(), &opts, Some(&*cb))
            .await
            .unwrap();

        let seen = events.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                (DownloadStatus::Starting, 32, Some(32)),
                (DownloadStatus::Verifying, 0, Some(32)),
                (DownloadStatus::Verifying, 32, Some(32)),
                (DownloadStatus::Complete, 32, Some(32)),
            ],
            "{seen:?}"
        );
    }

    /// `--dry-run` returns before the `.part` is even looked at: no request,
    /// the `.part` untouched.
    #[tokio::test]
    async fn dry_run_with_full_length_part_sends_nothing() {
        let mock_server = MockServer::start().await; // no mocks: any request 404s
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("disk.img.part"), vec![b'A'; 32]).unwrap();
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let file = test_file_meta("disk.img", 32);
        let opts = DownloadOpts {
            dry_run: true,
            ..Default::default()
        };

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None)
            .await
            .unwrap();

        assert_eq!(
            result.status,
            DownloadStatus::Skipped("dry run".to_string())
        );
        assert_eq!(result.bytes, 32);
        assert_eq!(
            std::fs::read(dir.path().join("disk.img.part"))
                .unwrap()
                .len(),
            32
        );
        assert!(!dir.path().join("disk.img").exists());
        assert!(mock_server.received_requests().await.unwrap().is_empty());
    }

    /// When the rename itself fails, the error surfaces and the `.part` is
    /// left where it was: the bytes are not lost to a permissions problem.
    #[cfg(unix)]
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_rename_failure_keeps_part() {
        use std::os::unix::fs::PermissionsExt;
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 32, Some("bytes */32")).await;
        let file = test_file_meta("disk.img", 32);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        // Restore before asserting so the tempdir can be cleaned up even if
        // an assertion fails.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        match &result {
            Err(IaError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied),
            other => panic!("expected Io(PermissionDenied), got {other:?}"),
        }
        assert!(!result.unwrap_err().is_retryable());
        assert_eq!(
            std::fs::read(dir.path().join("disk.img.part"))
                .unwrap()
                .len(),
            32
        );
        assert!(!dir.path().join("disk.img").exists());
    }

    /// A symlink `.part` whose target is longer than the file. Since #25 the
    /// link is removed before the resume offset is read, so no Range goes
    /// out at all: a plain GET completes the file and the target is never
    /// touched.
    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_part_longer_than_the_file_is_removed_and_the_file_downloaded() {
        use wiremock::matchers::header_exists;
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .and(header_exists("Range"))
            .respond_with(ResponseTemplate::new(416).insert_header("Content-Range", "bytes */32"))
            .mount(&mock_server)
            .await;
        let full = vec![b'F'; 32];
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(full.clone()))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let target_file = target_dir.path().join("target.bin");
        std::fs::write(&target_file, vec![b'A'; 40]).unwrap();
        let part_path = dir.path().join("disk.img.part");
        std::os::unix::fs::symlink(&target_file, &part_path).unwrap();
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("disk.img")).unwrap(), full);
        assert!(
            std::fs::symlink_metadata(&part_path).is_err(),
            "link removed"
        );
        assert_eq!(std::fs::read(&target_file).unwrap(), vec![b'A'; 40]);
        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{requests:#?}");
        assert!(requests[0].headers.get("range").is_none());
    }

    /// A `.part` that is a directory: not a regular file, so no Range is
    /// sent, and opening it for writing fails with an I/O error rather than
    /// anything being renamed.
    #[tokio::test]
    async fn directory_part_sends_no_range_and_fails_on_open() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'F'; 32]))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("disk.img.part")).unwrap();
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        assert!(matches!(result, Err(IaError::Io(_))), "got {result:?}");
        assert!(dir.path().join("disk.img.part").is_dir());
        assert!(!dir.path().join("disk.img").exists());
        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].headers.get("range").is_none());
    }

    /// The first response answered a Range request with 200, so the stale
    /// `.part` was truncated and the hasher started fresh. The full body
    /// then arrived with a stream error; the 416 at full length finishes
    /// the file and the md5 is of the new bytes, not the stale ones.
    #[tokio::test]
    async fn stream_retry_response_416_at_full_length_completes_after_resume_reset() {
        let body: Vec<u8> = (0..32u8).collect();
        let body_for_handler = body.clone();
        let ignores_range: ConnHandler = Box::new(move |mut stream, request| {
            Box::pin(async move {
                use tokio::io::AsyncWriteExt;
                assert_eq!(range_offset_of(&request), Some(12), "{request}");
                let head = "HTTP/1.1 200 OK\r\n\
                            content-length: 33\r\n\
                            connection: close\r\n\
                            \r\n";
                stream.write_all(head.as_bytes()).await.unwrap();
                send_all(&mut stream, &body_for_handler).await;
            })
        });
        let (client, server) = spawn_script_server(
            vec![ignores_range, range_not_satisfiable_at(32)],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data.bin.part"), vec![b'Z'; 12]).unwrap();
        let mut file = test_file_meta("data.bin", 32);
        file.md5 = Some("b4ffcb23737cec315a4a4d1aa2a620ce".to_string());
        let opts = DownloadOpts::default();

        let result = run_download(&client, &file, dir.path(), &opts)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        let records = server.await.unwrap();
        assert_eq!(records[1].range_offset(), Some(32));
    }

    /// Mid-stream: the first response's Last-Modified is kept when the 416
    /// has none.
    #[tokio::test]
    async fn stream_retry_response_416_keeps_first_response_last_modified() {
        let body: Vec<u8> = (0..32u8).collect();
        let (client, server) = spawn_script_server(
            vec![
                over_promising(
                    body.clone(),
                    "last-modified: Sun, 13 Sep 2020 12:26:40 GMT\r\n",
                ),
                range_not_satisfiable_at(32),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", 32); // metadata mtime 1700000000

        let result = run_download(&client, &file, dir.path(), &DownloadOpts::default())
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(mtime_secs(&dir.path().join("data.bin")), 1_600_000_000);
        server.await.unwrap();
    }

    /// Mid-stream: a Last-Modified on the 416 wins over the first
    /// response's and over the metadata.
    #[tokio::test]
    async fn stream_retry_response_416_last_modified_wins() {
        let body: Vec<u8> = (0..32u8).collect();
        let (client, server) = spawn_script_server(
            vec![
                over_promising(
                    body.clone(),
                    "last-modified: Sun, 13 Sep 2020 12:26:40 GMT\r\n",
                ),
                // 1500000000 = Fri, 14 Jul 2017 02:40:00 GMT
                range_not_satisfiable_with(32, "last-modified: Fri, 14 Jul 2017 02:40:00 GMT\r\n"),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", 32);

        let result = run_download(&client, &file, dir.path(), &DownloadOpts::default())
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(mtime_secs(&dir.path().join("data.bin")), 1_500_000_000);
        server.await.unwrap();
    }

    /// Two body-stream errors, then a 416 at full length. The hasher is
    /// carried across every re-request, so the md5 of the whole file comes
    /// out right.
    #[tokio::test]
    async fn stream_retry_response_416_after_two_re_requests_keeps_md5() {
        let body: Vec<u8> = (0..32u8).collect();
        let b1 = body.clone();
        let first: ConnHandler = Box::new(move |mut stream, request| {
            Box::pin(async move {
                send_head(&mut stream, &request, 33).await;
                send_all(&mut stream, &b1[..12]).await;
            })
        });
        let b2 = body.clone();
        let second: ConnHandler = Box::new(move |mut stream, request| {
            Box::pin(async move {
                use tokio::io::AsyncWriteExt;
                assert_eq!(range_offset_of(&request), Some(12), "{request}");
                let head = "HTTP/1.1 206 Partial Content\r\n\
                            content-length: 21\r\n\
                            content-range: bytes 12-31/32\r\n\
                            connection: close\r\n\
                            \r\n";
                stream.write_all(head.as_bytes()).await.unwrap();
                send_all(&mut stream, &b2[12..]).await;
            })
        });
        let (client, server) = spawn_script_server(
            vec![first, second, range_not_satisfiable_at(32)],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut file = test_file_meta("data.bin", 32);
        file.md5 = Some("b4ffcb23737cec315a4a4d1aa2a620ce".to_string());
        let opts = DownloadOpts::default();

        let result = run_download(&client, &file, dir.path(), &opts)
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), body);
        let records = server.await.unwrap();
        assert_eq!(records[1].range_offset(), Some(12));
        assert_eq!(records[2].range_offset(), Some(32));
    }

    /// Mid-stream 416 at full length for a file with no metadata size: the
    /// literal reading has no third party to agree, so the `.part` is
    /// deleted and the retryable restart follows, even though every byte
    /// had arrived. (A clean stream end would have finished it.)
    #[tokio::test]
    async fn stream_retry_response_416_without_metadata_size_restarts() {
        let body: Vec<u8> = (0..32u8).collect();
        let (client, server) = spawn_script_server(
            vec![
                over_promising(body.clone(), ""),
                range_not_satisfiable_at(32),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut file = test_file_meta("data.bin", 32);
        file.size = None;

        let result = run_download(&client, &file, dir.path(), &DownloadOpts::default()).await;

        match &result {
            Err(IaError::ResumeFailed { reason, .. }) => {
                assert!(
                    reason.contains("416 to a resume from byte 32 of its 32-byte copy")
                        && reason.contains("has no size that can confirm it")
                        && reason.contains("was removed")
                        && !reason.contains("restarts"),
                    "{reason}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert!(result.unwrap_err().is_retryable());
        assert!(!dir.path().join("data.bin.part").exists());
        assert!(!dir.path().join("data.bin").exists());
        server.await.unwrap();
    }

    /// The `_files.xml` twin of the test above.
    #[tokio::test]
    async fn stream_retry_response_416_on_files_xml_restarts() {
        let body: Vec<u8> = (0..32u8).collect();
        let (client, server) = spawn_script_server(
            vec![
                over_promising(body.clone(), ""),
                range_not_satisfiable_at(32),
            ],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        // run_download uses the identifier "slow-item".
        let file = test_file_meta("slow-item_files.xml", 100);

        let result = run_download(&client, &file, dir.path(), &DownloadOpts::default()).await;

        match &result {
            Err(IaError::ResumeFailed { reason, .. }) => {
                assert!(
                    reason.contains("416 to a resume from byte 32 of its 32-byte copy")
                        && reason.contains("has no size that can confirm it")
                        && reason.contains("was removed")
                        && !reason.contains("restarts"),
                    "{reason}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert!(!dir.path().join("slow-item_files.xml.part").exists());
        server.await.unwrap();
    }

    /// Mid-stream 416 without a parseable total: the plain HTTP error, the
    /// flushed bytes kept in `.part`.
    #[tokio::test]
    async fn stream_retry_response_416_without_content_range_is_an_http_error() {
        let body: Vec<u8> = (0..32u8).collect();
        let bare_416: ConnHandler = Box::new(|mut stream, _request| {
            Box::pin(async move {
                use tokio::io::AsyncWriteExt;
                let head = "HTTP/1.1 416 Range Not Satisfiable\r\n\
                            content-length: 0\r\n\
                            connection: close\r\n\
                            \r\n";
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.flush().await;
            })
        });
        let (client, server) = spawn_script_server(
            vec![over_promising(body.clone(), ""), bare_416],
            Duration::ZERO,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("data.bin", 32);

        let result = run_download(&client, &file, dir.path(), &DownloadOpts::default()).await;

        assert!(
            matches!(result, Err(IaError::Http { status: 416, .. })),
            "got {result:?}"
        );
        assert_eq!(
            std::fs::read(dir.path().join("data.bin.part")).unwrap(),
            body
        );
        assert!(!dir.path().join("data.bin").exists());
        server.await.unwrap();
    }

    // -- repeated wrong md5 stops the retries (#14) --

    fn item_with(identifier: &str, file: FileMetadata) -> crate::types::ItemMetadata {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};
        ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single(identifier.to_string())),
                ..Default::default()
            },
            files: vec![file],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        }
    }

    /// Serve `body` for the next `times` requests only. wiremock tries
    /// mocks in mount order and skips one whose budget is spent, so a
    /// sequence of these plays bodies in order.
    async fn mount_times(mock_server: &MockServer, status: u16, body: &[u8], times: u64) {
        Mock::given(method("GET"))
            .and(path("/download/bad-item/disk.img"))
            .respond_with(ResponseTemplate::new(status).set_body_bytes(body.to_vec()))
            .up_to_n_times(times)
            .mount(mock_server)
            .await;
    }

    async fn download_bad_item(
        mock_server: &MockServer,
        dir: &Path,
        md5: &str,
        retries: usize,
    ) -> ItemDownloadResult {
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let item = item_with("bad-item", test_file_meta_with_md5("disk.img", 16, md5));
        let opts = DownloadOpts {
            destdir: dir.to_path_buf(),
            retries,
            ..Default::default()
        };
        download_item_with_metadata(
            &client,
            "bad-item",
            &item,
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap()
    }

    fn failure_message(result: &ItemDownloadResult) -> String {
        match &result.results[0].status {
            DownloadStatus::Failed(msg) => msg.clone(),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// The same bytes twice means the wire is fine and the source or its
    /// metadata is wrong: stop after the second download, keep the copy.
    #[tokio::test]
    async fn same_wrong_md5_twice_stops_retrying() {
        let body_a = vec![b'A'; 16];
        let mock_server = MockServer::start().await;
        mount_times(&mock_server, 200, &body_a, 100).await;
        let dir = tempfile::tempdir().unwrap();

        let result = download_bad_item(&mock_server, dir.path(), WRONG_MD5, 5).await;

        assert_eq!(result.files_failed, 1, "{result:?}");
        let msg = failure_message(&result);
        assert!(msg.contains("twice in a row"), "{msg}");
        assert!(
            msg.contains("source file or its metadata is likely wrong"),
            "{msg}"
        );
        let kept = dir.path().join("bad-item").join("disk.img.md5-mismatch");
        assert!(msg.contains(&kept.display().to_string()), "{msg}");
        assert_eq!(std::fs::read(&kept).unwrap(), body_a);
        assert!(!dir.path().join("bad-item").join("disk.img.part").exists());
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 2);
    }

    /// Different wrong bytes each time means the transfer is corrupting
    /// data: keep retrying up to --retries, and keep the latest copy.
    #[tokio::test]
    async fn different_wrong_md5_keeps_retrying() {
        let mock_server = MockServer::start().await;
        mount_times(&mock_server, 200, &[b'A'; 16], 1).await;
        mount_times(&mock_server, 200, &[b'B'; 16], 1).await;
        mount_times(&mock_server, 200, &[b'C'; 16], 1).await;
        let dir = tempfile::tempdir().unwrap();

        let result = download_bad_item(&mock_server, dir.path(), WRONG_MD5, 2).await;

        assert_eq!(result.files_failed, 1, "{result:?}");
        let msg = failure_message(&result);
        assert!(!msg.contains("twice in a row"), "{msg}");
        assert!(msg.contains("checksum mismatch"), "{msg}");
        let kept = dir.path().join("bad-item").join("disk.img.md5-mismatch");
        assert_eq!(std::fs::read(&kept).unwrap(), vec![b'C'; 16]);
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 3);
    }

    /// A corrupt first transfer followed by a good one: the file completes
    /// and the bad copy is removed.
    #[tokio::test]
    async fn different_wrong_md5_then_success_completes_and_removes_kept_copy() {
        let good = vec![b'G'; 16];
        let mock_server = MockServer::start().await;
        mount_times(&mock_server, 200, &[b'A'; 16], 1).await;
        mount_times(&mock_server, 200, &good, 1).await;
        let dir = tempfile::tempdir().unwrap();

        let result = download_bad_item(&mock_server, dir.path(), &md5_hex(&good), 5).await;

        assert_eq!(result.files_downloaded, 1, "{result:?}");
        assert_eq!(result.files_failed, 0);
        let item_dir = dir.path().join("bad-item");
        assert_eq!(std::fs::read(item_dir.join("disk.img")).unwrap(), good);
        assert!(!item_dir.join("disk.img.md5-mismatch").exists());
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 2);
    }

    /// --retries 0: the first mismatch is final; the copy is kept.
    #[tokio::test]
    async fn retries_zero_keeps_the_mismatch_and_stops() {
        let body_a = vec![b'A'; 16];
        let mock_server = MockServer::start().await;
        mount_times(&mock_server, 200, &body_a, 100).await;
        let dir = tempfile::tempdir().unwrap();

        let result = download_bad_item(&mock_server, dir.path(), WRONG_MD5, 0).await;

        assert_eq!(result.files_failed, 1, "{result:?}");
        let msg = failure_message(&result);
        assert!(!msg.contains("twice in a row"), "{msg}");
        let kept = dir.path().join("bad-item").join("disk.img.md5-mismatch");
        assert_eq!(std::fs::read(&kept).unwrap(), body_a);
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 1);
    }

    /// "Twice in a row" means consecutive. A different error in between
    /// (here a 500) forgets the first mismatch, so the next mismatch is a
    /// first one again; the one after that is the repeat and stops the
    /// loop. Attempts: A (mismatch), 500 (reset), A (first again), A
    /// (repeat): four requests, with a budget that would have allowed five.
    /// The download transport has no retry middleware, so the 500 reaches
    /// the per-file loop once and the count is exact.
    #[tokio::test]
    async fn a_different_error_between_mismatches_resets_the_repeat_check() {
        let body_a = vec![b'A'; 16];
        let mock_server = MockServer::start().await;
        mount_times(&mock_server, 200, &body_a, 1).await;
        mount_times(&mock_server, 500, b"boom", 1).await;
        mount_times(&mock_server, 200, &body_a, 100).await;
        let dir = tempfile::tempdir().unwrap();

        let result = download_bad_item(&mock_server, dir.path(), WRONG_MD5, 4).await;

        assert_eq!(result.files_failed, 1, "{result:?}");
        let msg = failure_message(&result);
        assert!(msg.contains("twice in a row"), "{msg}");
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 4);
    }

    /// All download requests must send `cnt=0` to suppress the archive.org
    /// view-counter. Verified by gating the wiremock response on the
    /// `query_param("cnt", "0")` matcher — if the param is missing the
    /// request returns 404 and the test fails.
    #[tokio::test]
    async fn download_sends_cnt_zero_query_param() {
        use wiremock::matchers::query_param;

        let mock_server = MockServer::start().await;
        let body = b"counted? no.";

        Mock::given(method("GET"))
            .and(path("/download/test-item/test.txt"))
            .and(query_param("cnt", "0"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body.to_vec())
                    .insert_header("Last-Modified", "Thu, 01 Jan 2024 00:00:00 GMT"),
            )
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("test.txt", body.len() as u64);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .expect("download should succeed when cnt=0 is sent");

        assert_eq!(result.status, DownloadStatus::Complete);
    }

    #[test]
    fn ensure_cnt_zero_appends_when_no_query() {
        assert_eq!(
            ensure_cnt_zero("https://archive.org/download/item/file.txt"),
            "https://archive.org/download/item/file.txt?cnt=0"
        );
    }

    #[test]
    fn ensure_cnt_zero_appends_when_query_present() {
        assert_eq!(
            ensure_cnt_zero("https://archive.org/download/item/file.txt?foo=bar"),
            "https://archive.org/download/item/file.txt?foo=bar&cnt=0"
        );
    }

    #[test]
    fn ensure_cnt_zero_does_not_duplicate() {
        let already = "https://archive.org/download/item/file.txt?cnt=0";
        assert_eq!(ensure_cnt_zero(already), already);
        let already_mid = "https://archive.org/download/item/file.txt?foo=bar&cnt=0";
        assert_eq!(ensure_cnt_zero(already_mid), already_mid);
    }

    /// Zip member converted URLs use the quirky `…/file.jp2&ext=jpg` form
    /// (an `&ext=` segment without a preceding `?`). We treat that as
    /// "no query string" and append `?cnt=0`, preserving the existing
    /// `&ext=` segment in the path.
    #[test]
    fn ensure_cnt_zero_with_ia_ext_quirk() {
        assert_eq!(
            ensure_cnt_zero("https://archive.org/download/item/zip.zip/path/file.jp2&ext=jpg"),
            "https://archive.org/download/item/zip.zip/path/file.jp2&ext=jpg?cnt=0"
        );
    }

    /// `count_views: true` must omit the `cnt` parameter entirely so
    /// archive.org records the view. (Sending `cnt=1` would still
    /// suppress counting — the counter is gated on *absence* of `cnt`.)
    #[tokio::test]
    async fn download_with_count_views_omits_cnt_param() {
        use wiremock::matchers::query_param_is_missing;

        let mock_server = MockServer::start().await;
        let body = b"counted!";

        // Match only when `cnt` is absent from the query string. Any cnt
        // value (including cnt=0) means our opt-out is broken.
        Mock::given(method("GET"))
            .and(path("/download/test-item/test.txt"))
            .and(query_param_is_missing("cnt"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
            .mount(&mock_server)
            .await;

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("test.txt", body.len() as u64);

        let opts = DownloadOpts {
            count_views: true,
            ..Default::default()
        };
        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None)
            .await
            .expect("download with count_views=true should omit cnt entirely");
        assert_eq!(result.status, DownloadStatus::Complete);
    }

    // -- Content-Range parsing and the _files.xml exemption (#12) --

    #[test]
    fn content_range_total_parses_normal_form() {
        assert_eq!(parse_content_range_total("bytes 13-21/22"), Some(22));
        assert_eq!(parse_content_range_total("bytes 0-0/1"), Some(1));
    }

    #[test]
    fn content_range_total_accepts_unsatisfied_range_form() {
        assert_eq!(parse_content_range_total("bytes */22"), Some(22));
    }

    #[test]
    fn content_range_total_is_none_when_server_does_not_know_it() {
        assert_eq!(parse_content_range_total("bytes 13-21/*"), None);
    }

    #[test]
    fn content_range_total_unit_is_case_insensitive() {
        assert_eq!(parse_content_range_total("BYTES 13-21/22"), Some(22));
        assert_eq!(parse_content_range_total("  bytes 13-21/22  "), Some(22));
    }

    #[test]
    fn content_range_total_rejects_other_units_and_garbage() {
        assert_eq!(parse_content_range_total("items 1-2/3"), None);
        assert_eq!(parse_content_range_total("bytes 13-21"), None);
        assert_eq!(parse_content_range_total(""), None);
        assert_eq!(parse_content_range_total("bytes 1-2/abc"), None);
        assert_eq!(parse_content_range_total("bytes 1-2/"), None);
        assert_eq!(parse_content_range_total("bytes */*"), None);
    }

    #[test]
    fn content_range_span_parses_the_range() {
        assert_eq!(parse_content_range_span("bytes 13-21/22"), Some((13, 21)));
        assert_eq!(parse_content_range_span("bytes 13-21/*"), Some((13, 21)));
        assert_eq!(parse_content_range_span("BYTES 0-0/1"), Some((0, 0)));
    }

    #[test]
    fn content_range_span_rejects_the_unsatisfied_form_and_garbage() {
        assert_eq!(parse_content_range_span("bytes */22"), None);
        assert_eq!(parse_content_range_span("items 1-2/3"), None);
        assert_eq!(parse_content_range_span("bytes 21-13/22"), None);
        assert_eq!(parse_content_range_span("bytes 1-x/22"), None);
        assert_eq!(parse_content_range_span(""), None);
    }

    #[test]
    fn stream_retry_backoff_is_half_a_second_tripled() {
        let waits: Vec<_> = (1..=MAX_STREAM_RETRIES).map(stream_retry_backoff).collect();
        assert_eq!(
            waits,
            vec![
                Duration::from_millis(500),
                Duration::from_millis(1500),
                Duration::from_millis(4500)
            ]
        );
    }

    #[test]
    fn content_range_total_accepts_zero() {
        assert_eq!(parse_content_range_total("bytes */0"), Some(0));
    }

    #[test]
    fn files_xml_size_is_unknowable() {
        assert!(is_size_unknowable("abc", "abc_files.xml"));
    }

    #[test]
    fn other_files_have_knowable_sizes() {
        assert!(!is_size_unknowable("abc", "abc_meta.xml"));
        assert!(!is_size_unknowable("abc", "other_files.xml"));
        assert!(!is_size_unknowable("abc", "sub/abc_files.xml"));
        assert!(!is_size_unknowable("abc", "abc_files.xml.bak"));
    }

    // -- Content-Range check on 206 responses (#12) --

    /// Put a 5-byte `.part` on disk and mount a 206 mock for the Range
    /// request that follows. Returns the client and the destination dir.
    async fn mount_resume_206(
        mock_server: &MockServer,
        name: &str,
        content_range: &str,
    ) -> (IaClient, tempfile::TempDir) {
        use wiremock::matchers::header_exists;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(format!("{name}.part")), b"AAAAA").unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/download/test-item/{name}")))
            .and(header_exists("Range"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(vec![b'B'; 25])
                    .insert_header("Content-Range", content_range),
            )
            .mount(mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        (client, dir)
    }

    #[tokio::test]
    async fn content_range_total_mismatch_fails_permanently() {
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_resume_206(&mock_server, "disk.img", "bytes 5-29/30").await;
        // Metadata claims 40 bytes; the server says the file is 30.
        let file = test_file_meta("disk.img", 40);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match result {
            Err(IaError::ServerSizeMismatch {
                metadata_size,
                server_size,
                ..
            }) => {
                assert_eq!(metadata_size, 40);
                assert_eq!(server_size, 30);
            }
            other => panic!("expected ServerSizeMismatch, got {other:?}"),
        }
        // Nothing was written: .part is untouched and no final file exists.
        let part = std::fs::read(dir.path().join("disk.img.part")).unwrap();
        assert_eq!(part, b"AAAAA");
        assert!(!dir.path().join("disk.img").exists());
    }

    #[tokio::test]
    async fn content_range_star_total_is_ignored() {
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_resume_206(&mock_server, "disk.img", "bytes 5-29/*").await;
        let file = test_file_meta("disk.img", 30);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        let got = std::fs::read(dir.path().join("disk.img")).unwrap();
        assert_eq!(got.len(), 30);
        assert_eq!(&got[..5], b"AAAAA");
    }

    #[tokio::test]
    async fn content_range_mismatch_on_files_xml_is_ignored() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_206(&mock_server, "test-item_files.xml", "bytes 5-29/30").await;
        // Metadata size is wrong by construction for _files.xml.
        let file = test_file_meta("test-item_files.xml", 40);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, 30);
    }

    // -- post-stream byte-count check (#12) --

    /// Mount the two responses a short-then-resumed download sees: a 200
    /// carrying only the first 20 of 32 bytes, and a 206 for the Range
    /// request that follows with the remaining 12. wiremock tries mocks in
    /// mount order, so the Range-only mock goes first.
    async fn mount_short_then_range(mock_server: &MockServer, item: &str, name: &str) -> Vec<u8> {
        use wiremock::matchers::header_exists;
        let full: Vec<u8> = (0..32u8).collect();
        Mock::given(method("GET"))
            .and(path(format!("/download/{item}/{name}")))
            .and(header_exists("Range"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(full[20..].to_vec())
                    .insert_header("Content-Range", "bytes 20-31/32"),
            )
            .mount(mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/download/{item}/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(full[..20].to_vec()))
            .mount(mock_server)
            .await;
        full
    }

    // -- 416 on a resume Range request (#12 follow-up) --

    /// Put a `.part` of `part_len` bytes on disk and answer the Range
    /// request that follows with 416, carrying `content_range` if given.
    async fn mount_resume_416(
        mock_server: &MockServer,
        name: &str,
        part_len: usize,
        content_range: Option<&str>,
    ) -> (IaClient, tempfile::TempDir) {
        use wiremock::matchers::header_exists;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(format!("{name}.part")),
            vec![b'A'; part_len],
        )
        .unwrap();
        let mut template = ResponseTemplate::new(416);
        if let Some(content_range) = content_range {
            template = template.insert_header("Content-Range", content_range);
        }
        Mock::given(method("GET"))
            .and(path(format!("/download/test-item/{name}")))
            .and(header_exists("Range"))
            .respond_with(template)
            .mount(mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        (client, dir)
    }

    #[tokio::test]
    async fn range_not_satisfiable_with_different_total_fails_permanently() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 40, Some("bytes */30")).await;
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match result {
            Err(IaError::ServerSizeMismatch {
                metadata_size,
                server_size,
                ..
            }) => {
                assert_eq!(metadata_size, 32);
                assert_eq!(server_size, 30);
            }
            other => panic!("expected ServerSizeMismatch, got {other:?}"),
        }
        // Server and metadata disagree; nothing is written and the .part is
        // left alone, as with the Content-Range check on a 206.
        let part = std::fs::read(dir.path().join("disk.img.part")).unwrap();
        assert_eq!(part.len(), 40);
        assert!(!dir.path().join("disk.img").exists());
    }

    #[tokio::test]
    async fn range_not_satisfiable_at_metadata_total_deletes_part_and_restarts() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 40, Some("bytes */32")).await;
        // A plain GET (no Range) gets the whole file.
        let full = vec![b'F'; 32];
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(full.clone()))
            .mount(&mock_server)
            .await;
        let file = test_file_meta("disk.img", 32);

        let first = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        // The .part already holds at least the whole file. It is removed and
        // the error is retryable so the next attempt starts from byte 0.
        match &first {
            Err(IaError::ResumeFailed { reason, .. }) => {
                assert!(
                    reason.contains("416 to a resume from byte 40 of its 32-byte copy")
                        && reason.contains("longer than the file")
                        && reason.contains("was removed")
                        && !reason.contains("restarts"),
                    "{reason}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert!(first.unwrap_err().is_retryable());
        assert!(!dir.path().join("disk.img.part").exists());
        assert!(!dir.path().join("disk.img").exists());

        let second = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(second.status, DownloadStatus::Complete);
        assert_eq!(std::fs::read(dir.path().join("disk.img")).unwrap(), full);

        // Exactly two requests: the Range request that drew the 416 and the
        // plain GET that followed.
        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "{requests:#?}");
        assert!(requests[0].headers.get("range").is_some());
        assert!(requests[1].headers.get("range").is_none());
    }

    /// End to end through the outer retry loop: the 416 at the metadata
    /// total deletes `.part`, the retryable error earns a second attempt,
    /// and the plain GET that follows completes the file.
    #[tokio::test]
    async fn range_not_satisfiable_at_metadata_total_recovers_through_outer_retry_loop() {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};
        use wiremock::matchers::header_exists;

        let mock_server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let item_dir = dir.path().join("stale-item");
        std::fs::create_dir_all(&item_dir).unwrap();
        std::fs::write(item_dir.join("disk.img.part"), vec![b'A'; 40]).unwrap();
        Mock::given(method("GET"))
            .and(path("/download/stale-item/disk.img"))
            .and(header_exists("Range"))
            .respond_with(ResponseTemplate::new(416).insert_header("Content-Range", "bytes */32"))
            .expect(1)
            .mount(&mock_server)
            .await;
        let full = vec![b'F'; 32];
        Mock::given(method("GET"))
            .and(path("/download/stale-item/disk.img"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(full.clone()))
            .expect(1)
            .mount(&mock_server)
            .await;

        let item = ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single("stale-item".to_string())),
                ..Default::default()
            },
            files: vec![test_file_meta("disk.img", 32)],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        };

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            retries: 1,
            ..Default::default()
        };
        let semaphore = Arc::new(Semaphore::new(1));

        let result =
            download_item_with_metadata(&client, "stale-item", &item, &opts, semaphore, None)
                .await
                .unwrap();

        assert_eq!(result.files_downloaded, 1, "{result:?}");
        assert_eq!(result.files_failed, 0);
        assert_eq!(std::fs::read(item_dir.join("disk.img")).unwrap(), full);
        assert!(!item_dir.join("disk.img.part").exists());
    }

    #[tokio::test]
    async fn range_not_satisfiable_on_files_xml_deletes_part() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "test-item_files.xml", 40, Some("bytes */30")).await;
        // Metadata size is wrong by construction for _files.xml, so the
        // server's total is the only length that counts.
        let file = test_file_meta("test-item_files.xml", 100);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match result {
            Err(IaError::ResumeFailed { reason, .. }) => {
                assert!(
                    reason.contains("416 to a resume from byte 40 of its 30-byte copy")
                        && reason.contains("longer than the file")
                        && reason.contains("was removed")
                        && !reason.contains("restarts"),
                    "{reason}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert!(!dir.path().join("test-item_files.xml.part").exists());
    }

    #[tokio::test]
    async fn range_not_satisfiable_without_content_range_is_an_http_error() {
        let mock_server = MockServer::start().await;
        let (client, dir) = mount_resume_416(&mock_server, "disk.img", 40, None).await;
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        // Without a total there is nothing to compare; today's behavior.
        assert!(
            matches!(result, Err(IaError::Http { status: 416, .. })),
            "got {result:?}"
        );
        assert!(dir.path().join("disk.img.part").exists());
    }

    /// Callers that send no Range header (scandata, zip listing) must keep
    /// seeing a 416 as the plain HTTP error it always was.
    #[tokio::test]
    async fn fetch_response_416_without_range_is_an_http_error() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .respond_with(ResponseTemplate::new(416).insert_header("Content-Range", "bytes */30"))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let url = client.url("/download/test-item/disk.img");

        let result = fetch_response(&client, &url, None, false).await;

        assert!(
            matches!(result, Err(IaError::Http { status: 416, .. })),
            "got {result:?}"
        );
    }

    // -- 416 at the file's full length finishes the file (#12 follow-up) --

    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_completes_without_redownload() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 32, Some("bytes */32")).await;
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        // .part length, 416 total, and metadata size all agree: the .part is
        // the whole file and is renamed into place without another request.
        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, 32);
        assert_eq!(
            std::fs::read(dir.path().join("disk.img")).unwrap(),
            vec![b'A'; 32]
        );
        assert!(!dir.path().join("disk.img.part").exists());

        // The mtime comes from the item metadata, as a 416 carries no
        // Last-Modified here.
        let mtime = std::fs::metadata(dir.path().join("disk.img"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(mtime, 1700000000);

        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{requests:#?}");
        assert!(requests[0].headers.get("range").is_some());
    }

    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_verifies() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 32, Some("bytes */32")).await;
        let file = test_file_meta_with_md5("disk.img", 32, &md5_hex(&[b'A'; 32]));

        let events: Arc<std::sync::Mutex<Vec<DownloadStatus>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let cb: Arc<dyn Fn(DownloadProgress) + Send + Sync> = Arc::new(move |p| {
            if let Ok(mut v) = captured.lock() {
                v.push(p.status);
            }
        });
        let opts = DownloadOpts::default();

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, Some(&*cb))
            .await
            .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, 32);
        assert_eq!(
            std::fs::read(dir.path().join("disk.img")).unwrap(),
            vec![b'A'; 32]
        );
        assert!(!dir.path().join("disk.img.part").exists());

        // The .part was hashed on disk, so the UI saw a Verifying event
        // before Complete.
        let seen = events.lock().unwrap();
        let verifying_idx = seen.iter().position(|s| *s == DownloadStatus::Verifying);
        let complete_idx = seen.iter().position(|s| *s == DownloadStatus::Complete);
        assert!(verifying_idx.is_some(), "no Verifying event: {seen:?}");
        assert!(complete_idx.is_some(), "no Complete event: {seen:?}");
        assert!(verifying_idx < complete_idx, "{seen:?}");

        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{requests:#?}");
    }

    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_md5_mismatch_keeps_md5_mismatch() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 32, Some("bytes */32")).await;
        let file = test_file_meta_with_md5("disk.img", 32, "00000000000000000000000000000000");
        let opts = DownloadOpts::default();

        let result = download_file(&client, "test-item", &file, dir.path(), &opts, None).await;

        // The .part has the right length but the wrong bytes. The md5
        // compare catches it exactly as it would after a stream, and keeps
        // the bytes as .md5-mismatch (#14).
        assert!(
            matches!(result, Err(IaError::ChecksumMismatch { .. })),
            "got {result:?}"
        );
        assert!(!dir.path().join("disk.img.part").exists());
        assert!(!dir.path().join("disk.img").exists());
        assert_eq!(
            std::fs::read(dir.path().join("disk.img.md5-mismatch")).unwrap(),
            vec![b'A'; 32]
        );

        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{requests:#?}");
    }

    /// A symlink `.part` whose target has the agreed length never reaches
    /// the 416 shortcut: the link is removed before the resume offset is
    /// read (#25), so a plain GET goes out and completes on the first
    /// attempt. The 416 mock here would only answer a Range request.
    #[cfg(unix)]
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_through_symlink_part_never_reaches_the_shortcut()
    {
        use wiremock::matchers::header_exists;
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .and(header_exists("Range"))
            .respond_with(ResponseTemplate::new(416).insert_header("Content-Range", "bytes */32"))
            .mount(&mock_server)
            .await;
        let full = vec![b'F'; 32];
        Mock::given(method("GET"))
            .and(path("/download/test-item/disk.img"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(full.clone()))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let target_file = target_dir.path().join("target.bin");
        std::fs::write(&target_file, vec![b'A'; 32]).unwrap();
        let target_mtime = std::fs::metadata(&target_file).unwrap().modified().unwrap();
        let part_path = dir.path().join("disk.img.part");
        std::os::unix::fs::symlink(&target_file, &part_path).unwrap();
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        let final_meta = std::fs::symlink_metadata(dir.path().join("disk.img")).unwrap();
        assert!(!final_meta.file_type().is_symlink());
        assert_eq!(std::fs::read(dir.path().join("disk.img")).unwrap(), full);
        assert!(
            std::fs::symlink_metadata(&part_path).is_err(),
            "link removed"
        );
        // The target is untouched: same bytes, same mtime.
        assert_eq!(std::fs::read(&target_file).unwrap(), vec![b'A'; 32]);
        assert_eq!(
            std::fs::metadata(&target_file).unwrap().modified().unwrap(),
            target_mtime
        );
        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{requests:#?}");
        assert!(requests[0].headers.get("range").is_none());
    }

    /// With no metadata size there is no third party to agree, so the
    /// shortcut does not apply: the .part is deleted and the download
    /// restarts from byte 0, as PR #26 left it.
    #[tokio::test]
    async fn range_not_satisfiable_at_part_length_without_metadata_size_restarts() {
        let mock_server = MockServer::start().await;
        let (client, dir) =
            mount_resume_416(&mock_server, "disk.img", 32, Some("bytes */32")).await;
        let mut file = test_file_meta("disk.img", 32);
        file.size = None;

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        match &result {
            Err(IaError::ResumeFailed { reason, .. }) => {
                assert!(
                    reason.contains("416 to a resume from byte 32 of its 32-byte copy")
                        && reason.contains("has no size that can confirm it")
                        && reason.contains("was removed")
                        && !reason.contains("restarts"),
                    "{reason}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert!(result.unwrap_err().is_retryable());
        assert!(!dir.path().join("disk.img.part").exists());
        assert!(!dir.path().join("disk.img").exists());
    }

    #[tokio::test]
    async fn short_body_keeps_part_and_returns_retryable_error() {
        let mock_server = MockServer::start().await;
        let full = mount_short_then_range(&mock_server, "test-item", "disk.img").await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("disk.img", 32);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(r) => panic!("expected an error, got {r:?}"),
        };
        assert!(
            matches!(
                err,
                IaError::DownloadSizeMismatch {
                    expected: 32,
                    received: 20,
                    ..
                }
            ),
            "got {err:?}"
        );
        assert!(err.is_retryable());
        let part = std::fs::read(dir.path().join("disk.img.part")).unwrap();
        assert_eq!(part, &full[..20]);
        assert!(!dir.path().join("disk.img").exists());
    }

    #[tokio::test]
    async fn short_body_then_rerun_resumes_and_completes() {
        let mock_server = MockServer::start().await;
        let full = mount_short_then_range(&mock_server, "test-item", "disk.img").await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("disk.img", 32);

        let first = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;
        assert!(matches!(first, Err(IaError::DownloadSizeMismatch { .. })));

        let second = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(second.status, DownloadStatus::Complete);
        assert_eq!(second.bytes, 32);
        let got = std::fs::read(dir.path().join("disk.img")).unwrap();
        assert_eq!(got, full);
        assert!(!dir.path().join("disk.img.part").exists());

        // Exactly two requests: the short 200 and one Range request.
        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "{requests:#?}");
        let range = requests[1]
            .headers
            .get("range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(range, "bytes=20-");
    }

    #[tokio::test]
    async fn short_body_recovers_through_outer_retry_loop() {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};

        let mock_server = MockServer::start().await;
        let full = mount_short_then_range(&mock_server, "short-item", "disk.img").await;

        let item = ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single("short-item".to_string())),
                ..Default::default()
            },
            files: vec![test_file_meta("disk.img", 32)],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        };

        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            retries: 1,
            ..Default::default()
        };
        let semaphore = Arc::new(Semaphore::new(1));

        let result =
            download_item_with_metadata(&client, "short-item", &item, &opts, semaphore, None)
                .await
                .unwrap();

        assert_eq!(result.files_downloaded, 1, "{result:?}");
        assert_eq!(result.files_failed, 0);
        let got = std::fs::read(dir.path().join("short-item/disk.img")).unwrap();
        assert_eq!(got, full);
    }

    #[tokio::test]
    async fn short_body_with_verification_keeps_part() {
        let mock_server = MockServer::start().await;
        mount_short_then_range(&mock_server, "test-item", "disk.img").await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        // An md5 that cannot match 20 bytes of data.
        let file = test_file_meta_with_md5("disk.img", 32, WRONG_MD5);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;

        // The size check runs before the md5 check, which would have deleted
        // the .part file.
        assert!(
            matches!(result, Err(IaError::DownloadSizeMismatch { .. })),
            "got {result:?}"
        );
        assert!(dir.path().join("disk.img.part").exists());
    }

    #[tokio::test]
    async fn file_without_size_is_unaffected() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/nosize.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'Z'; 20]))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut file = test_file_meta("nosize.bin", 0);
        file.size = None;

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, 20);
    }

    #[tokio::test]
    async fn files_xml_size_mismatch_is_ignored() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/test-item_files.xml"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'<'; 20]))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta("test-item_files.xml", 100);

        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, 20);
    }

    /// Serve `body_len` bytes for `name` in `test-item`, whose metadata
    /// records a size of 100, and return the download result and the
    /// destination directory.
    async fn download_oversized(
        name: &str,
        body_len: usize,
    ) -> (Result<FileDownloadResult>, tempfile::TempDir) {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/download/test-item/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'<'; body_len]))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = test_file_meta(name, 100);
        let result = download_file(
            &client,
            "test-item",
            &file,
            dir.path(),
            &DownloadOpts::default(),
            None,
        )
        .await;
        (result, dir)
    }

    /// #116: the item's own file list is exempt from the mid-stream
    /// oversize check as well as the end-of-stream one, so a body far past
    /// its recorded size completes.
    #[tokio::test]
    async fn files_xml_longer_than_metadata_size_completes() {
        let (result, dir) = download_oversized("test-item_files.xml", 2000).await;
        let result = result.expect("_files.xml is exempt from the size check");
        assert_eq!(result.status, DownloadStatus::Complete);
        assert_eq!(result.bytes, 2000);
        let on_disk = std::fs::read(dir.path().join("test-item_files.xml")).unwrap();
        assert_eq!(on_disk.len(), 2000);
    }

    /// #116: the exemption is by name; any other file with the same sizes
    /// is still abandoned mid-stream and its `.part` removed.
    #[tokio::test]
    async fn other_xml_longer_than_metadata_size_is_rejected() {
        let (result, dir) = download_oversized("test-item_meta.xml", 2000).await;
        assert!(
            matches!(
                result,
                Err(IaError::DownloadTooLarge {
                    expected: 100,
                    received,
                    ..
                }) if received > 1124
            ),
            "{result:?}"
        );
        assert!(!dir.path().join("test-item_meta.xml.part").exists());
        assert!(!dir.path().join("test-item_meta.xml").exists());
    }

    // -- Names that differ only in case (#115) --

    /// Mount `case-item` whose files are `files` (name, body, number of
    /// download requests expected) in that order, all with the same mtime,
    /// and download it. Returns the item result, the destination
    /// directory, and the progress events.
    async fn download_case_item(
        files: &[(&str, &[u8], u64)],
    ) -> (ItemDownloadResult, tempfile::TempDir, Vec<DownloadProgress>) {
        let mock_server = MockServer::start().await;
        let listed: Vec<_> = files
            .iter()
            .map(|(name, body, _)| {
                serde_json::json!({
                    "name": name,
                    "size": body.len().to_string(),
                    "mtime": "1700000000",
                    "source": "original",
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/metadata/case-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"identifier": "case-item"},
                "files": listed,
            })))
            .mount(&mock_server)
            .await;
        for (name, body, expect) in files {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/download/case-item/{}",
                    urlencoding::encode(name)
                )))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
                .expect(*expect)
                .mount(&mock_server)
                .await;
        }
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let progress: Arc<dyn Fn(DownloadProgress) + Send + Sync> =
            Arc::new(move |p| sink.lock().unwrap().push(p));
        let result = download_item(
            &client,
            "case-item",
            &opts,
            Arc::new(Semaphore::new(4)),
            Some(progress),
        )
        .await
        .unwrap();
        // Verifies each mock's `expect`.
        drop(mock_server);
        let events = events.lock().unwrap().clone();
        (result, dir, events)
    }

    fn status_of<'a>(result: &'a ItemDownloadResult, name: &str) -> &'a DownloadStatus {
        &result
            .results
            .iter()
            .find(|r| r.file_name == name)
            .unwrap_or_else(|| panic!("no result for {name}"))
            .status
    }

    fn assert_refused(result: &ItemDownloadResult, name: &str, kept: &str) {
        match status_of(result, name) {
            DownloadStatus::Failed(msg) => {
                assert!(msg.contains(name) && msg.contains(kept), "{msg}");
                assert!(msg.contains("only in letter case"), "{msg}");
            }
            other => panic!("{name}: expected Failed, got {other:?}"),
        }
    }

    /// The names `case_only_collisions` pairs: for each of `names`, the
    /// earlier name it collides with.
    fn collisions_of(names: &[&str]) -> Vec<Option<String>> {
        let files: Vec<_> = names.iter().map(|n| test_file_meta(n, 1)).collect();
        case_only_collisions(&files)
    }

    #[test]
    fn collision_key_folds_case_beyond_plain_lowercase() {
        // Pairs that lowercase differently but are one name on APFS and NTFS.
        for (a, b) in [
            ("\u{17f}.txt", "s.txt"),        // long s
            ("\u{b5}m.txt", "\u{3bc}m.txt"), // micro sign, Greek mu
            ("\u{3d0}.txt", "\u{3b2}.txt"),  // beta symbol, beta
            (
                "\u{39f}\u{394}\u{39f}\u{3a3} 1.txt",
                "\u{3bf}\u{3b4}\u{3bf}\u{3c3} 1.txt",
            ), // final sigma
        ] {
            assert_eq!(
                collisions_of(&[a, b]),
                [None, Some(a.to_string())],
                "{a} {b}"
            );
        }
    }

    #[test]
    fn collision_key_ignores_empty_and_dot_path_parts() {
        assert_eq!(
            collisions_of(&["./Photo.txt", "photo.txt"]),
            [None, Some("./Photo.txt".to_string())]
        );
        assert_eq!(
            collisions_of(&["Dir//a.txt", "dir/a.txt"]),
            [None, Some("Dir//a.txt".to_string())]
        );
    }

    #[test]
    fn collision_key_keeps_distinct_names_apart() {
        assert_eq!(
            collisions_of(&[
                "a.txt",
                "a.txt.bak",
                "b/a.txt",
                "a/b.txt",
                "\u{e9}.txt",
                "e.txt"
            ]),
            [None, None, None, None, None, None]
        );
    }

    /// The later of two names that differ only in case is refused without
    /// a request, the earlier downloads with its own bytes, and the
    /// summary counts one failure.
    #[tokio::test]
    async fn case_only_collision_refuses_the_later_file() {
        let (result, dir, events) =
            download_case_item(&[("Photo.txt", b"AAAA", 1), ("photo.txt", b"bbbbb", 0)]).await;

        assert_eq!(*status_of(&result, "Photo.txt"), DownloadStatus::Complete);
        assert_refused(&result, "photo.txt", "Photo.txt");
        assert_eq!(result.files_total, 2);
        assert_eq!(result.files_downloaded, 1);
        assert_eq!(result.files_skipped, 0);
        assert_eq!(result.files_failed, 1);

        let item_dir = dir.path().join("case-item");
        let names: Vec<_> = std::fs::read_dir(&item_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["Photo.txt"]);
        assert_eq!(std::fs::read(item_dir.join("Photo.txt")).unwrap(), b"AAAA");

        assert!(
            events.iter().any(
                |e| e.file_name == "photo.txt" && matches!(e.status, DownloadStatus::Failed(_))
            ),
            "no Failed progress event for photo.txt: {events:?}"
        );
    }

    /// Equal size and mtime: the later file used to be reported skipped
    /// against the earlier file's bytes; it is refused instead.
    #[tokio::test]
    async fn case_only_collision_with_equal_size_is_refused_not_skipped() {
        let (result, dir, _) =
            download_case_item(&[("Photo.txt", b"AAAA", 1), ("photo.txt", b"bbbb", 0)]).await;
        assert_eq!(*status_of(&result, "Photo.txt"), DownloadStatus::Complete);
        assert_refused(&result, "photo.txt", "Photo.txt");
        assert_eq!(result.files_failed, 1);
        let item_dir = dir.path().join("case-item");
        assert_eq!(std::fs::read(item_dir.join("Photo.txt")).unwrap(), b"AAAA");
    }

    /// A collision anywhere in the path counts, not only in the last part.
    #[tokio::test]
    async fn case_only_collision_in_a_directory_name_is_refused() {
        let (result, _dir, _) =
            download_case_item(&[("Dir/a.txt", b"AAAA", 1), ("dir/A.txt", b"bbbbb", 0)]).await;
        assert_eq!(*status_of(&result, "Dir/a.txt"), DownloadStatus::Complete);
        assert_refused(&result, "dir/A.txt", "Dir/a.txt");
        assert_eq!(result.files_failed, 1);
    }

    /// Every later name in a group is refused, each naming the file that
    /// was kept.
    #[tokio::test]
    async fn case_only_collision_refuses_every_later_name() {
        let (result, _dir, _) = download_case_item(&[
            ("a.txt", b"one", 1),
            ("A.txt", b"two!", 0),
            ("a.TXT", b"three", 0),
        ])
        .await;
        assert_eq!(*status_of(&result, "a.txt"), DownloadStatus::Complete);
        assert_refused(&result, "A.txt", "a.txt");
        assert_refused(&result, "a.TXT", "a.txt");
        assert_eq!(result.files_downloaded, 1);
        assert_eq!(result.files_failed, 2);
    }

    /// Names that differ by more than case all download; similar names in
    /// different directories do not collide.
    #[tokio::test]
    async fn distinct_names_all_download() {
        let (result, dir, _) = download_case_item(&[
            ("Photo.txt", b"AAAA", 1),
            ("photo2.txt", b"bbbbb", 1),
            ("x/Photo.txt", b"cc", 1),
        ])
        .await;
        assert_eq!(result.files_downloaded, 3);
        assert_eq!(result.files_failed, 0);
        let item_dir = dir.path().join("case-item");
        assert_eq!(std::fs::read(item_dir.join("Photo.txt")).unwrap(), b"AAAA");
        assert_eq!(
            std::fs::read(item_dir.join("photo2.txt")).unwrap(),
            b"bbbbb"
        );
        assert_eq!(std::fs::read(item_dir.join("x/Photo.txt")).unwrap(), b"cc");
    }

    // -- Retry-After on the per-file retry loop --

    /// Mount the item metadata for one 5-byte file and serve the download
    /// GET with `status` (and `retry_after`, when given) once, then 200.
    async fn mount_flaky_file(
        mock_server: &MockServer,
        item: &str,
        status: u16,
        retry_after: Option<&str>,
    ) {
        Mock::given(method("GET"))
            .and(path(format!("/metadata/{item}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"identifier": item},
                "files": [{"name": "f.txt", "size": "5", "source": "original"}]
            })))
            .mount(mock_server)
            .await;
        let mut first = ResponseTemplate::new(status).set_body_string("later");
        if let Some(value) = retry_after {
            first = first.insert_header("Retry-After", value);
        }
        Mock::given(method("GET"))
            .and(path(format!("/download/{item}/f.txt")))
            .respond_with(first)
            .up_to_n_times(1)
            .expect(1)
            .mount(mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/download/{item}/f.txt")))
            .respond_with(ResponseTemplate::new(200).set_body_string("hello"))
            .expect(1)
            .mount(mock_server)
            .await;
    }

    async fn download_flaky_item(
        mock_server: &MockServer,
        item: &str,
        retries: usize,
    ) -> (ItemDownloadResult, Duration, tempfile::TempDir) {
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            retries,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let result = download_item(&client, item, &opts, Arc::new(Semaphore::new(1)), None)
            .await
            .unwrap();
        (result, started.elapsed(), dir)
    }

    /// A 429 on the file GET is retried after the server's Retry-After.
    #[tokio::test]
    async fn file_429_with_retry_after_waits_the_header() {
        let mock_server = MockServer::start().await;
        mount_flaky_file(&mock_server, "ra-429", 429, Some("3")).await;
        let (result, elapsed, dir) = download_flaky_item(&mock_server, "ra-429", 3).await;
        assert_eq!(result.files_downloaded, 1, "{:?}", result.results);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ra-429").join("f.txt")).unwrap(),
            "hello"
        );
        assert!(
            elapsed >= Duration::from_secs(3),
            "Retry-After: 3 was not waited for ({elapsed:?})"
        );
        mock_server.verify().await;
    }

    /// So is a 503 with Retry-After: the header, not the schedule. Three
    /// seconds, because the old fixed first wait was 2 s and a 1 s header
    /// could not tell the two apart.
    #[tokio::test]
    async fn file_503_with_retry_after_waits_the_header() {
        let mock_server = MockServer::start().await;
        mount_flaky_file(&mock_server, "ra-503", 503, Some("3")).await;
        let (result, elapsed, _dir) = download_flaky_item(&mock_server, "ra-503", 3).await;
        assert_eq!(result.files_downloaded, 1, "{:?}", result.results);
        assert!(
            elapsed >= Duration::from_secs(3),
            "Retry-After: 3 was not waited for ({elapsed:?})"
        );
        mock_server.verify().await;
    }

    /// Without the header the first retry waits a jittered draw of at most
    /// 1 s (the standard schedule), not the old fixed 2 s.
    #[tokio::test]
    async fn file_retry_without_retry_after_uses_the_standard_schedule() {
        let mock_server = MockServer::start().await;
        mount_flaky_file(&mock_server, "ra-none", 503, None).await;
        let (result, elapsed, _dir) = download_flaky_item(&mock_server, "ra-none", 1).await;
        assert_eq!(result.files_downloaded, 1, "{:?}", result.results);
        assert!(
            elapsed < Duration::from_secs(2),
            "the first retry waited {elapsed:?}; the schedule's first cap is 1 s"
        );
        mock_server.verify().await;
    }

    // -- the 429 rule on the per-file retry loop (#226) --

    /// A 429 with `Retry-After: 0` is not resent at once: the 429 rule
    /// waits at least 1 s (`retry::RATE_LIMIT_MIN_WAIT`).
    #[tokio::test]
    async fn file_429_with_retry_after_zero_waits_the_floor() {
        let mock_server = MockServer::start().await;
        mount_flaky_file(&mock_server, "ra-429-zero", 429, Some("0")).await;
        let (result, elapsed, _dir) = download_flaky_item(&mock_server, "ra-429-zero", 3).await;
        assert_eq!(result.files_downloaded, 1, "{:?}", result.results);
        assert!(
            elapsed >= crate::retry::RATE_LIMIT_MIN_WAIT,
            "a 429 with Retry-After: 0 was resent after {elapsed:?}, under the 1 s floor"
        );
        mock_server.verify().await;
    }

    /// A 429 whose `Retry-After` is over the rule's 10 minute cap is not
    /// waited out: the file fails at once, naming the wait, with one
    /// request sent and the rest of `--retries` unused.
    #[tokio::test]
    async fn file_429_with_retry_after_over_the_cap_fails_at_once() {
        let mock_server = MockServer::start().await;
        let item = "ra-429-cap";
        Mock::given(method("GET"))
            .and(path(format!("/metadata/{item}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"identifier": item},
                "files": [{"name": "f.txt", "size": "5", "source": "original"}]
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/download/{item}/f.txt")))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3601"))
            .expect(1)
            .mount(&mock_server)
            .await;
        let (result, _elapsed, _dir) = tokio::time::timeout(
            Duration::from_secs(30),
            download_flaky_item(&mock_server, item, 3),
        )
        .await
        .expect("a Retry-After over the 10 minute cap was waited out");
        assert_eq!(result.files_failed, 1, "{:?}", result.results);
        assert!(
            matches!(
                &result.results[0].status,
                DownloadStatus::Failed(message)
                    if message == "rate limited (retry after 3601s)"
            ),
            "{:?}",
            result.results
        );
        mock_server.verify().await;
    }

    /// Mount metadata for `item` with `files` 5-byte files, and answer
    /// every download GET 429 with `Retry-After: 3601`.
    async fn mount_item_asking_for_an_hour(mock_server: &MockServer, item: &str, files: usize) {
        let listed: Vec<_> = (1..=files)
            .map(|n| serde_json::json!({"name": format!("f{n}.txt"), "size": "5", "source": "original"}))
            .collect();
        Mock::given(method("GET"))
            .and(path(format!("/metadata/{item}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"identifier": item},
                "files": listed,
            })))
            .mount(mock_server)
            .await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex(format!(
                "^/download/{item}/"
            )))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3601"))
            .mount(mock_server)
            .await;
    }

    /// The download GETs `mock_server` received.
    async fn download_requests(mock_server: &MockServer) -> usize {
        mock_server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().starts_with("/download/"))
            .count()
    }

    /// An over-cap 429 on one file stops the run: the item's other files
    /// are not sent and have no result, and the stop carries the wait.
    /// One file at a time, so exactly one request may be sent.
    #[tokio::test]
    async fn file_429_over_the_cap_stops_the_run() {
        let mock_server = MockServer::start().await;
        mount_item_asking_for_an_hour(&mock_server, "stop-item", 3).await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            download_item(
                &client,
                "stop-item",
                &opts,
                Arc::new(Semaphore::new(1)),
                None,
            ),
        )
        .await
        .expect("a Retry-After over the cap was waited out")
        .unwrap();

        assert_eq!(download_requests(&mock_server).await, 1);
        assert_eq!(result.files_failed, 1, "{:?}", result.results);
        assert_eq!(result.files_stopped, 2);
        assert_eq!(result.results.len(), 1);
        assert_eq!(opts.stop.stopped(), Some(3601));

        // Another item of the same run is not started: not even its
        // metadata is read.
        let before = mock_server.received_requests().await.unwrap().len();
        let err = download_item(
            &client,
            "stop-item",
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, IaError::Interrupted), "{err:?}");
        assert_eq!(mock_server.received_requests().await.unwrap().len(), before);
    }

    /// With no retries left (`-R 0`), an over-cap 429 still fails as
    /// `rate limited` and stops the run, not as a plain HTTP 429.
    #[tokio::test]
    async fn file_429_over_the_cap_with_no_retries_is_rate_limited() {
        let mock_server = MockServer::start().await;
        mount_item_asking_for_an_hour(&mock_server, "stop-r0", 1).await;
        let (result, _elapsed, _dir) = download_flaky_item(&mock_server, "stop-r0", 0).await;
        assert_eq!(
            result.results[0].status,
            DownloadStatus::Failed("rate limited (retry after 3601s)".to_string())
        );
    }

    /// An over-cap 429 on the item's metadata read stops the run too.
    #[tokio::test]
    async fn metadata_429_over_the_cap_stops_the_run() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/metadata/meta-stop"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3601"))
            .expect(1)
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let opts = DownloadOpts::default();

        let err = download_item(
            &client,
            "meta-stop",
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap_err();

        assert!(
            matches!(err, IaError::RateLimited { retry_after: 3601 }),
            "{err:?}"
        );
        assert_eq!(opts.stop.stopped(), Some(3601));
        mock_server.verify().await;
    }

    /// No request, and no redirect hop, goes out once the run is stopped,
    /// whichever caller sends it: a file already transferring that has to
    /// re-request after a dropped connection, a redirect, a range.
    #[tokio::test]
    async fn a_stopped_run_sends_no_request() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("hello"))
            .expect(0)
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let opts = DownloadOpts::default();
        opts.stop.stop(3601);

        let err = fetch_response_via(
            client.no_redirect_http(),
            &client,
            &format!("{}/download/x/f.txt", mock_server.uri()),
            Some(ByteRange::From(2)),
            false,
            Some(&opts),
            None,
        )
        .await
        .unwrap_err();

        assert!(matches!(err, IaError::Interrupted), "{err:?}");
        mock_server.verify().await;
    }

    /// An item's metadata read waiting out a 429 under the cap stops
    /// waiting when the run is stopped, and is not sent again.
    #[tokio::test]
    async fn a_metadata_read_waiting_on_a_429_ends_on_the_stop() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/metadata/slow-item"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "300"))
            .expect(1)
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let stop = crate::rate_limit::RateLimiter::new();
        let read = tokio::spawn({
            let (client, stop) = (client.clone(), stop.clone());
            async move { read_item_metadata(&client, "slow-item", &stop).await }
        });
        // Wait for the first answer: the read is then in its 300 s wait.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while mock_server.received_requests().await.unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "no metadata request");
            tokio::task::yield_now().await;
        }

        stop.stop(3601);
        let result = tokio::time::timeout(Duration::from_secs(30), read)
            .await
            .expect("the metadata read kept waiting after the stop")
            .unwrap();

        assert!(matches!(result, Err(IaError::Interrupted)), "{result:?}");
        mock_server.verify().await;
    }

    /// The wait each kind of failure gets before a resend.
    #[test]
    fn retry_wait_follows_the_429_rule_only_for_a_429() {
        let backoff = crate::retry::backoff_policy(
            crate::retry::STANDARD_MIN_DELAY,
            crate::retry::STANDARD_MAX_DELAY,
            5,
        );
        let http = |status, retry_after| IaError::Http {
            status,
            message: String::new(),
            retry_after,
        };
        // A 5xx keeps the server's value as given, 0 included.
        assert_eq!(
            retry_wait(&http(503, Some(0)), &backoff, 0),
            Ok(Duration::ZERO)
        );
        assert_eq!(
            retry_wait(&http(503, Some(3601)), &backoff, 0),
            Ok(Duration::from_secs(3601))
        );
        // A 429: at least 1 s; no header is 1 s plus the first draw.
        assert_eq!(
            retry_wait(&http(429, Some(0)), &backoff, 0).map(|w| w >= Duration::from_secs(1)),
            Ok(true)
        );
        let first = retry_wait(&http(429, None), &backoff, 0).unwrap();
        assert!(first >= Duration::from_secs(1) && first <= Duration::from_secs(2));
        assert_eq!(
            retry_wait(&http(429, Some(5)), &backoff, 0),
            Ok(Duration::from_secs(5))
        );
        assert_eq!(
            retry_wait(&IaError::RateLimited { retry_after: 7 }, &backoff, 0),
            Ok(Duration::from_secs(7))
        );
        // Over the cap: no resend; the server's value is handed back.
        assert_eq!(retry_wait(&http(429, Some(601)), &backoff, 0), Err(601));
        assert_eq!(
            retry_wait(&IaError::RateLimited { retry_after: 601 }, &backoff, 0),
            Err(601)
        );
        // The cap itself is still waited.
        assert_eq!(
            retry_wait(&http(429, Some(600)), &backoff, 0),
            Ok(Duration::from_secs(600))
        );
    }

    /// The error built from a non-success response carries its Retry-After,
    /// so the loop above can read it after the response is gone.
    #[tokio::test]
    async fn http_error_from_carries_retry_after() {
        let response: reqwest::Response = http::Response::builder()
            .status(503)
            .header("Retry-After", "5")
            .body("busy")
            .unwrap()
            .into();
        let err = http_error_from(response).await;
        assert!(
            matches!(
                err,
                IaError::Http {
                    status: 503,
                    retry_after: Some(5),
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(err.retry_after(), Some(5));
    }

    // -- Item files named like another file's working paths (#270) --

    /// Mount `wp-item` whose files are `files` (name, body, number of
    /// download requests expected) in that order, each with its md5, and
    /// download the files named in `selected` (all when empty) with
    /// `permits` at a time. `on_disk` is written under the item directory
    /// first. Returns the item result and the destination directory.
    async fn download_working_path_item(
        files: &[(&str, &[u8], u64)],
        selected: &[&str],
        on_disk: &[(&str, &[u8])],
        permits: usize,
    ) -> (ItemDownloadResult, tempfile::TempDir) {
        let mock_server = MockServer::start().await;
        let listed: Vec<_> = files
            .iter()
            .map(|(name, body, _)| {
                serde_json::json!({
                    "name": name,
                    "size": body.len().to_string(),
                    "md5": md5_hex(body),
                    "mtime": "1700000000",
                    "source": "original",
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/metadata/wp-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"identifier": "wp-item"},
                "files": listed,
            })))
            .mount(&mock_server)
            .await;
        for (name, body, expect) in files {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/download/wp-item/{}",
                    urlencoding::encode(name)
                )))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
                .expect(*expect)
                .mount(&mock_server)
                .await;
        }
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let item_dir = dir.path().join("wp-item");
        std::fs::create_dir_all(&item_dir).unwrap();
        for (name, body) in on_disk {
            std::fs::write(item_dir.join(name), body).unwrap();
            // The metadata mtime, so a file of the listed size is skipped
            // as already downloaded.
            std::fs::File::options()
                .write(true)
                .open(item_dir.join(name))
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
                .unwrap();
        }
        let mut opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        opts.filter.names = selected.iter().map(|s| s.to_string()).collect();
        let result = download_item(
            &client,
            "wp-item",
            &opts,
            Arc::new(Semaphore::new(permits)),
            None,
        )
        .await
        .unwrap();
        // Verifies each mock's `expect`.
        drop(mock_server);
        (result, dir)
    }

    fn assert_refused_for_working_path(result: &ItemDownloadResult, name: &str, other: &str) {
        match status_of(result, name) {
            DownloadStatus::Failed(msg) => {
                assert!(msg.contains(name) && msg.contains(other), "{msg}");
            }
            other_status => panic!("{name}: expected Failed, got {other_status:?}"),
        }
    }

    /// The case the review sweep confirmed: `a.bin.part` downloads first,
    /// then `a.bin` would take it as its partial download. `a.bin` is
    /// refused; `a.bin.part` keeps its own bytes.
    #[tokio::test]
    async fn item_file_named_dot_part_is_not_taken_as_a_partial_download() {
        let (result, dir) = download_working_path_item(
            &[("a.bin.part", &[b'B'; 10], 1), ("a.bin", &[b'A'; 20], 0)],
            &[],
            &[],
            1,
        )
        .await;
        assert_eq!(
            status_of(&result, "a.bin.part"),
            &DownloadStatus::Complete,
            "{:?}",
            result.results
        );
        assert_refused_for_working_path(&result, "a.bin", "a.bin.part");
        assert_eq!(result.files_downloaded, 1);
        assert_eq!(result.files_failed, 1);
        let item_dir = dir.path().join("wp-item");
        assert_eq!(
            std::fs::read(item_dir.join("a.bin.part")).unwrap(),
            [b'B'; 10]
        );
        assert!(!item_dir.join("a.bin").exists());
    }

    /// Both at the same time, `a.bin` listed first: `a.bin` never starts, so
    /// neither download can rename over the other's working file.
    #[tokio::test]
    async fn item_file_named_dot_part_downloading_at_the_same_time() {
        let (result, dir) = download_working_path_item(
            &[("a.bin", &[b'A'; 20], 0), ("a.bin.part", &[b'B'; 10], 1)],
            &[],
            &[],
            4,
        )
        .await;
        assert_eq!(status_of(&result, "a.bin.part"), &DownloadStatus::Complete);
        assert_refused_for_working_path(&result, "a.bin", "a.bin.part");
        let item_dir = dir.path().join("wp-item");
        assert_eq!(
            std::fs::read(item_dir.join("a.bin.part")).unwrap(),
            [b'B'; 10]
        );
        assert!(!item_dir.join("a.bin").exists());
        assert!(!item_dir.join("a.bin.part.part").exists());
    }

    /// An earlier run left the item file `a.bin.part` on disk; a run that
    /// selects only `a.bin` must not resume from it.
    #[tokio::test]
    async fn item_file_named_dot_part_on_disk_from_an_earlier_run_is_left_alone() {
        let (result, dir) = download_working_path_item(
            &[("a.bin.part", &[b'B'; 10], 0), ("a.bin", &[b'A'; 20], 0)],
            &["a.bin"],
            &[("a.bin.part", &[b'B'; 10])],
            1,
        )
        .await;
        assert_eq!(result.files_total, 1);
        assert_refused_for_working_path(&result, "a.bin", "a.bin.part");
        let item_dir = dir.path().join("wp-item");
        assert_eq!(
            std::fs::read(item_dir.join("a.bin.part")).unwrap(),
            [b'B'; 10]
        );
        assert!(!item_dir.join("a.bin").exists());
    }

    /// The item lists `a.bin.part`, but this run selects only `a.bin` and
    /// nothing is at `a.bin.part`: nothing can be lost, so `a.bin`
    /// downloads, as on main.
    #[tokio::test]
    async fn dot_part_neither_selected_nor_on_disk_does_not_refuse() {
        let (result, dir) = download_working_path_item(
            &[("a.bin.part", &[b'B'; 10], 0), ("a.bin", &[b'A'; 20], 1)],
            &["a.bin"],
            &[],
            1,
        )
        .await;
        assert_eq!(
            status_of(&result, "a.bin"),
            &DownloadStatus::Complete,
            "{:?}",
            result.results
        );
        let item_dir = dir.path().join("wp-item");
        assert_eq!(std::fs::read(item_dir.join("a.bin")).unwrap(), [b'A'; 20]);
    }

    /// A rerun over a folder that already holds both files, complete: both
    /// are skipped, as on main, not refused.
    #[tokio::test]
    async fn complete_file_is_skipped_before_the_working_path_check() {
        let (result, dir) = download_working_path_item(
            &[("a.bin.part", &[b'B'; 10], 0), ("a.bin", &[b'A'; 20], 0)],
            &[],
            &[("a.bin.part", &[b'B'; 10]), ("a.bin", &[b'A'; 20])],
            1,
        )
        .await;
        assert_eq!(result.files_skipped, 2, "{:?}", result.results);
        assert_eq!(result.files_failed, 0);
        let item_dir = dir.path().join("wp-item");
        assert_eq!(
            std::fs::read(item_dir.join("a.bin.part")).unwrap(),
            [b'B'; 10]
        );
    }

    /// Only `a.bin` selected, complete on disk beside the item's
    /// `a.bin.part`: skipped, and `a.bin.part` is not read.
    #[tokio::test]
    async fn complete_file_beside_an_item_dot_part_on_disk_is_skipped() {
        let (result, _dir) = download_working_path_item(
            &[("a.bin.part", &[b'B'; 10], 0), ("a.bin", &[b'A'; 20], 0)],
            &["a.bin"],
            &[("a.bin.part", &[b'B'; 10]), ("a.bin", &[b'A'; 20])],
            1,
        )
        .await;
        assert!(
            matches!(status_of(&result, "a.bin"), DownloadStatus::Skipped(_)),
            "{:?}",
            result.results
        );
    }

    /// The item lists `A.bin.part` (5 bytes) and `a.bin.part` (10 bytes),
    /// one key apart only in case. An earlier run left the item's 10-byte
    /// `a.bin.part`; it matches `a.bin.part`'s listing, though not
    /// `A.bin.part`'s, so `a.bin` is refused and the file is left alone.
    #[tokio::test]
    async fn every_listed_file_under_a_case_folded_name_is_compared() {
        let (result, dir) = download_working_path_item(
            &[
                ("A.bin.part", &[b'C'; 5], 0),
                ("a.bin.part", &[b'B'; 10], 0),
                ("a.bin", &[b'A'; 20], 0),
            ],
            &["a.bin"],
            &[("a.bin.part", &[b'B'; 10])],
            1,
        )
        .await;
        assert_refused_for_working_path(&result, "a.bin", "a.bin.part");
        let item_dir = dir.path().join("wp-item");
        assert_eq!(
            std::fs::read(item_dir.join("a.bin.part")).unwrap(),
            [b'B'; 10]
        );
        assert!(!item_dir.join("a.bin").exists());
    }

    /// `<name>.md5-mismatch` is the other working path: a verified download
    /// of `a.bin` removes it as an earlier kept copy.
    #[tokio::test]
    async fn item_file_named_dot_md5_mismatch_is_not_removed() {
        let (result, dir) = download_working_path_item(
            &[
                ("a.bin.md5-mismatch", &[b'M'; 7], 1),
                ("a.bin", &[b'A'; 20], 0),
            ],
            &[],
            &[],
            1,
        )
        .await;
        assert_eq!(
            status_of(&result, "a.bin.md5-mismatch"),
            &DownloadStatus::Complete
        );
        assert_refused_for_working_path(&result, "a.bin", "a.bin.md5-mismatch");
        let item_dir = dir.path().join("wp-item");
        assert_eq!(
            std::fs::read(item_dir.join("a.bin.md5-mismatch")).unwrap(),
            [b'M'; 7]
        );
    }

    /// Unrelated names, and a `.part` of another file, are not refused.
    #[tokio::test]
    async fn names_that_are_not_working_paths_all_download() {
        let (result, _dir) = download_working_path_item(
            &[
                ("a.bin", &[b'A'; 20], 1),
                ("b.bin.part", &[b'B'; 10], 1),
                ("a.binpart", &[b'C'; 5], 1),
            ],
            &[],
            &[],
            2,
        )
        .await;
        assert_eq!(result.files_downloaded, 3, "{:?}", result.results);
    }

    // -- A resume answered with a 206 for another range (#271) --

    /// `f.txt` is `hello world!` (12 bytes, no md5); `ri-item/f.txt.part`
    /// holds `hello `. The first answer to `Range: bytes=6-` is `first`;
    /// any later one is the right range.
    async fn download_resumed_with_first_answer(
        first: ResponseTemplate,
    ) -> (ItemDownloadResult, tempfile::TempDir) {
        use wiremock::matchers::header;
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/metadata/ri-item"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {"identifier": "ri-item"},
                "files": [{"name": "f.txt", "size": "12", "source": "original"}]
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/download/ri-item/f.txt"))
            .and(header("Range", "bytes=6-"))
            .respond_with(first)
            .up_to_n_times(1)
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/download/ri-item/f.txt"))
            .and(header("Range", "bytes=6-"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(b"world!".to_vec())
                    .insert_header("Content-Range", "bytes 6-11/12"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ri-item")).unwrap();
        std::fs::write(dir.path().join("ri-item").join("f.txt.part"), b"hello ").unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            retries: 2,
            ..Default::default()
        };
        let result = download_item(&client, "ri-item", &opts, Arc::new(Semaphore::new(1)), None)
            .await
            .unwrap();
        mock_server.verify().await;
        (result, dir)
    }

    /// The sweep's case: `bytes 7-11/12` to a request for `bytes=6-` is not
    /// appended at byte 6; the request is sent again and the file is right.
    #[tokio::test]
    async fn resume_206_for_another_range_is_not_written() {
        let (result, dir) = download_resumed_with_first_answer(
            ResponseTemplate::new(206)
                .set_body_bytes(b"orld!".to_vec())
                .insert_header("Content-Range", "bytes 7-11/12"),
        )
        .await;
        assert_eq!(result.files_downloaded, 1, "{:?}", result.results);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ri-item").join("f.txt")).unwrap(),
            "hello world!"
        );
    }

    /// A 206 without a `Content-Range` does not say where its bytes go.
    #[tokio::test]
    async fn resume_206_without_content_range_is_not_written() {
        let (result, dir) = download_resumed_with_first_answer(
            ResponseTemplate::new(206).set_body_bytes(b"orld!".to_vec()),
        )
        .await;
        assert_eq!(result.files_downloaded, 1, "{:?}", result.results);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ri-item").join("f.txt")).unwrap(),
            "hello world!"
        );
    }

    /// A server that always answers another range: the file fails with the
    /// retryable `ResumeFailed` and the `.part` is as it was.
    #[tokio::test]
    async fn resume_206_for_another_range_keeps_the_part() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/test-item/f.txt"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(b"orld!".to_vec())
                    .insert_header("Content-Range", "bytes 7-11/12"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt.part"), b"hello ").unwrap();
        let result = download_file(
            &client,
            "test-item",
            &test_file_meta("f.txt", 12),
            dir.path(),
            &no_verify_opts(),
            None,
        )
        .await;
        match result {
            Err(e @ IaError::ResumeFailed { .. }) => {
                assert!(e.is_retryable());
                let text = e.to_string();
                assert!(
                    text.contains("bytes 7-11/12") && text.contains("6"),
                    "{text}"
                );
            }
            other => panic!("expected ResumeFailed, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(dir.path().join("f.txt.part")).unwrap(),
            b"hello "
        );
        assert!(!dir.path().join("f.txt").exists());
    }

    /// A 206 that starts past byte 6, answering the re-request after
    /// a dropped stream: not appended either.
    fn answering_another_range(body: &'static [u8], content_range: &'static str) -> ConnHandler {
        Box::new(move |mut stream, request| {
            Box::pin(async move {
                assert_eq!(range_offset_of(&request), Some(6), "{request}");
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     content-length: {}\r\n\
                     content-range: {content_range}\r\n\
                     connection: close\r\n\
                     \r\n",
                    body.len()
                );
                send_all(&mut stream, head.as_bytes()).await;
                send_all(&mut stream, body).await;
            })
        })
    }

    #[tokio::test]
    async fn re_request_answered_with_another_range_is_not_written() {
        let (client, server) = spawn_script_server(
            vec![
                chopping(b"hello world!".to_vec(), 6),
                answering_another_range(b"orld!", "bytes 7-11/12"),
            ],
            Duration::from_millis(200),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let result = run_download(
            &client,
            &test_file_meta("f.txt", 12),
            dir.path(),
            &no_verify_opts(),
        )
        .await;
        server.await.unwrap();
        assert!(
            matches!(result, Err(IaError::ResumeFailed { .. })),
            "expected ResumeFailed, got {result:?}"
        );
        assert_eq!(
            std::fs::read(dir.path().join("f.txt.part")).unwrap(),
            b"hello "
        );
        assert!(!dir.path().join("f.txt").exists());
    }

    #[test]
    fn working_path_collisions_names_the_other_file() {
        let files: Vec<_> = ["a.bin", "A.BIN.part", "c", "c.md5-mismatch", "d.part"]
            .iter()
            .map(|n| test_file_meta(n, 1))
            .collect();
        let selected = vec![files[3].clone()];
        let taken = |suffix, other: &str, selected| WorkingPathFile {
            suffix,
            other: other.to_string(),
            selected,
            size: Some(1),
            md5: None,
        };
        assert_eq!(
            working_path_collisions(&files, &selected),
            vec![
                vec![taken(".part", "A.BIN.part", false)],
                vec![],
                vec![taken(".md5-mismatch", "c.md5-mismatch", true)],
                vec![],
                vec![],
            ]
        );
    }

    // -- The working-path check is made once, before the first attempt --

    /// An item listing `files` (name, size, md5), as `download_item` reads it.
    fn listed_item(
        identifier: &str,
        files: &[(&str, usize, Option<String>)],
    ) -> crate::types::ItemMetadata {
        let files: Vec<_> = files
            .iter()
            .map(|(name, size, md5)| {
                let mut f = serde_json::json!({
                    "name": name,
                    "size": size.to_string(),
                    "mtime": "1700000000",
                    "source": "original",
                });
                if let Some(md5) = md5 {
                    f["md5"] = serde_json::json!(md5);
                }
                f
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "metadata": {"identifier": identifier},
            "files": files,
        }))
        .unwrap()
    }

    /// Only `disk.img` selected; the item merely lists `disk.img.part`. A
    /// short body leaves this download's own `.part`, and the retry resumes
    /// it, as `short_body_recovers_through_outer_retry_loop` does without
    /// the listed name.
    #[tokio::test]
    async fn listed_dot_part_does_not_stop_the_retry_of_a_short_body() {
        let mock_server = MockServer::start().await;
        let full = mount_short_then_range(&mock_server, "short-item", "disk.img").await;
        let item = listed_item(
            "short-item",
            &[("disk.img", 32, None), ("disk.img.part", 10, None)],
        );
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            retries: 1,
            ..Default::default()
        };
        opts.filter.names = vec!["disk.img".to_string()];
        let result = download_item_with_metadata(
            &client,
            "short-item",
            &item,
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.files_downloaded, 1, "{result:?}");
        assert_eq!(
            std::fs::read(dir.path().join("short-item/disk.img")).unwrap(),
            full
        );
        assert!(!dir.path().join("short-item/disk.img.part").exists());
    }

    /// Only `a.bin` selected; the item merely lists `a.bin.md5-mismatch`.
    /// The first answer has wrong bytes and is kept at `.md5-mismatch`;
    /// the retry downloads the right bytes and removes the kept copy.
    #[tokio::test]
    async fn listed_md5_mismatch_does_not_stop_the_retry_after_a_mismatch() {
        let good = vec![b'A'; 20];
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/mm-item/a.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'X'; 20]))
            .up_to_n_times(1)
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/download/mm-item/a.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(good.clone()))
            .expect(1)
            .mount(&mock_server)
            .await;
        let item = listed_item(
            "mm-item",
            &[
                ("a.bin", 20, Some(md5_hex(&good))),
                ("a.bin.md5-mismatch", 7, Some(md5_hex(&[b'M'; 7]))),
            ],
        );
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            retries: 2,
            ..Default::default()
        };
        opts.filter.names = vec!["a.bin".to_string()];
        let result = download_item_with_metadata(
            &client,
            "mm-item",
            &item,
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap();
        mock_server.verify().await;
        assert_eq!(result.files_downloaded, 1, "{result:?}");
        assert_eq!(
            std::fs::read(dir.path().join("mm-item/a.bin")).unwrap(),
            good
        );
        assert!(!dir.path().join("mm-item/a.bin.md5-mismatch").exists());
    }

    /// An interrupted download of `a.bin` left its partial at `a.bin.part`
    /// (6 bytes). The item also lists a 10-byte `a.bin.part`, so the
    /// partial cannot be that file: the rerun resumes it.
    #[tokio::test]
    async fn rerun_resumes_a_partial_beside_a_listed_dot_part_of_another_size() {
        use wiremock::matchers::header;
        let good: Vec<u8> = (0..20u8).collect();
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/rr-item/a.bin"))
            .and(header("Range", "bytes=6-"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(good[6..].to_vec())
                    .insert_header("Content-Range", "bytes 6-19/20"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;
        let item = listed_item(
            "rr-item",
            &[
                ("a.bin", 20, Some(md5_hex(&good))),
                ("a.bin.part", 10, Some(md5_hex(&[b'B'; 10]))),
            ],
        );
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("rr-item")).unwrap();
        std::fs::write(dir.path().join("rr-item/a.bin.part"), &good[..6]).unwrap();
        let mut opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        opts.filter.names = vec!["a.bin".to_string()];
        let result = download_item_with_metadata(
            &client,
            "rr-item",
            &item,
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap();
        mock_server.verify().await;
        assert_eq!(result.files_downloaded, 1, "{result:?}");
        assert_eq!(
            std::fs::read(dir.path().join("rr-item/a.bin")).unwrap(),
            good
        );
    }

    /// The same size as the listed `a.bin.part` but other bytes (its md5
    /// differs): the partial of `a.bin`, resumed.
    #[tokio::test]
    async fn rerun_resumes_a_partial_of_the_listed_size_with_another_md5() {
        use wiremock::matchers::header;
        let good: Vec<u8> = (0..20u8).collect();
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/rr2-item/a.bin"))
            .and(header("Range", "bytes=10-"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(good[10..].to_vec())
                    .insert_header("Content-Range", "bytes 10-19/20"),
            )
            .expect(1)
            .mount(&mock_server)
            .await;
        let item = listed_item(
            "rr2-item",
            &[
                ("a.bin", 20, Some(md5_hex(&good))),
                ("a.bin.part", 10, Some(md5_hex(&[b'B'; 10]))),
            ],
        );
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("rr2-item")).unwrap();
        std::fs::write(dir.path().join("rr2-item/a.bin.part"), &good[..10]).unwrap();
        let mut opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        opts.filter.names = vec!["a.bin".to_string()];
        let result = download_item_with_metadata(
            &client,
            "rr2-item",
            &item,
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap();
        mock_server.verify().await;
        assert_eq!(result.files_downloaded, 1, "{result:?}");
        assert_eq!(
            std::fs::read(dir.path().join("rr2-item/a.bin")).unwrap(),
            good
        );
    }

    // -- destination paths that are not UTF-8 (#286) --

    /// A file in a folder whose name holds the byte 0xE9, which is not UTF-8.
    #[cfg(unix)]
    fn non_utf8_file() -> (PathBuf, PathBuf) {
        use std::os::unix::ffi::OsStrExt;
        let dir = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/caf\xe9"));
        let file = dir.join("a.bin");
        (dir, file)
    }

    #[cfg(unix)]
    #[test]
    fn working_paths_keep_non_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let (dir, file) = non_utf8_file();
        let part = part_path(&file);
        let journal = parallel::journal_path(&part);
        for (path, name) in [
            (part.clone(), b"a.bin.part".as_slice()),
            (mismatch_path(&file), b"a.bin.md5-mismatch".as_slice()),
            (journal, b"a.bin.part.json".as_slice()),
        ] {
            assert_eq!(path.parent(), Some(dir.as_path()), "{path:?}");
            assert_eq!(path.file_name().unwrap().as_bytes(), name, "{path:?}");
        }
    }

    /// A UTF-8 path gives the same working paths as the `format!` the
    /// download used before, so `.part` files left by it are still found.
    #[test]
    fn utf8_working_paths_are_unchanged() {
        let file = Path::new("dest/caf\u{e9} \u{1F600}/sub dir/a b.tar.gz");
        assert_eq!(
            part_path(file),
            PathBuf::from(format!("{}.part", file.display()))
        );
        assert_eq!(
            mismatch_path(file),
            PathBuf::from(format!("{}.md5-mismatch", file.display()))
        );
        assert_eq!(
            parallel::journal_path(&part_path(file)),
            PathBuf::from(format!("{}.part.json", file.display()))
        );
    }

    /// A whole item download into a folder whose name is not UTF-8. Skipped
    /// where the filesystem refuses the name (as on macOS).
    #[cfg(unix)]
    #[tokio::test]
    async fn item_download_into_a_non_utf8_folder_completes() {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};
        use std::os::unix::ffi::OsStrExt;

        let root = tempfile::tempdir().unwrap();
        let destdir = root.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        if let Err(e) = std::fs::create_dir(&destdir) {
            eprintln!("skipped: this filesystem refuses a name that is not UTF-8: {e}");
            return;
        }

        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/nonutf8-item/a.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"data!".to_vec()))
            .mount(&mock_server)
            .await;
        let item = ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single("nonutf8-item".to_string())),
                ..Default::default()
            },
            files: vec![test_file_meta("a.bin", 5)],
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        };
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let opts = DownloadOpts {
            destdir: destdir.clone(),
            ..Default::default()
        };

        let result = download_item_with_metadata(
            &client,
            "nonutf8-item",
            &item,
            &opts,
            Arc::new(Semaphore::new(1)),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.files_downloaded, 1, "{:?}", result.results);
        assert_eq!(
            std::fs::read(destdir.join("nonutf8-item/a.bin")).unwrap(),
            b"data!"
        );
    }

    // -- a closed semaphore and a panicking file task (#288) --

    fn item_with_files(identifier: &str, names: &[&str]) -> crate::types::ItemMetadata {
        use crate::types::{ItemMetadata, MetadataFields, MetadataValue};
        ItemMetadata {
            metadata: MetadataFields {
                identifier: Some(MetadataValue::Single(identifier.to_string())),
                ..Default::default()
            },
            files: names.iter().map(|n| test_file_meta(n, 5)).collect(),
            server: None,
            d1: None,
            d2: None,
            dir: None,
            files_count: None,
            item_size: None,
            is_dark: false,
            extra: HashMap::new(),
        }
    }

    /// A progress callback that records every event.
    fn recording_progress() -> (
        Arc<std::sync::Mutex<Vec<DownloadProgress>>>,
        Arc<dyn Fn(DownloadProgress) + Send + Sync>,
    ) {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let progress: Arc<dyn Fn(DownloadProgress) + Send + Sync> =
            Arc::new(move |p: DownloadProgress| sink.lock().unwrap().push(p));
        (events, progress)
    }

    /// A semaphore the caller closed: each file is reported by its own name
    /// as failed, with a progress event, and no file task panics.
    #[tokio::test]
    async fn closed_semaphore_fails_each_file_by_name() {
        let mock_server = MockServer::start().await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let item = item_with_files("closed-sem", &["a.bin", "b.bin"]);
        let semaphore = Arc::new(Semaphore::new(0));
        semaphore.close();
        let (events, progress) = recording_progress();

        let result = download_item_with_metadata(
            &client,
            "closed-sem",
            &item,
            &opts,
            semaphore,
            Some(progress),
        )
        .await
        .unwrap();

        assert_eq!(result.files_failed, 2, "{:?}", result.results);
        let names: Vec<&str> = result
            .results
            .iter()
            .map(|r| r.file_name.as_str())
            .collect();
        assert_eq!(names, ["a.bin", "b.bin"]);
        for r in &result.results {
            match &r.status {
                DownloadStatus::Failed(msg) => {
                    assert!(!msg.contains("panic"), "{msg}");
                    assert!(msg.contains("closed"), "{msg}");
                }
                other => panic!("{}: {other:?}", r.file_name),
            }
        }
        let events = events.lock().unwrap();
        for name in ["a.bin", "b.bin"] {
            assert!(
                events
                    .iter()
                    .any(|e| e.file_name == name && matches!(e.status, DownloadStatus::Failed(_))),
                "no Failed event for {name}: {events:?}"
            );
        }
        assert!(
            mock_server.received_requests().await.unwrap().is_empty(),
            "nothing is requested"
        );
    }

    /// A file task that panics is reported against its own file name, not
    /// "unknown"; the other file is unaffected.
    #[tokio::test]
    async fn panicking_file_task_is_reported_by_file_name() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download/panic-item/ok.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"data!".to_vec()))
            .mount(&mock_server)
            .await;
        let client = IaClient::from_config(mock_config(&mock_server.uri())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = DownloadOpts {
            destdir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let item = item_with_files("panic-item", &["boom.bin", "ok.bin"]);
        let progress: Arc<dyn Fn(DownloadProgress) + Send + Sync> =
            Arc::new(|p: DownloadProgress| {
                if p.file_name == "boom.bin" {
                    panic!("injected panic for boom.bin");
                }
            });

        let result = download_item_with_metadata(
            &client,
            "panic-item",
            &item,
            &opts,
            Arc::new(Semaphore::new(2)),
            Some(progress),
        )
        .await
        .unwrap();

        let boom = result
            .results
            .iter()
            .find(|r| r.file_name == "boom.bin")
            .unwrap_or_else(|| panic!("boom.bin not reported: {:?}", result.results));
        assert!(
            matches!(&boom.status, DownloadStatus::Failed(m) if m.contains("panic")),
            "{:?}",
            boom.status
        );
        assert!(result.results.iter().all(|r| r.file_name != "unknown"));
        assert_eq!(result.files_downloaded, 1, "{:?}", result.results);
    }
}
