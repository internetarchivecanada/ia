use serde::Serialize;
use std::path::PathBuf;

use crate::format::format_bytes;

/// Structured error wrapper for `--json` mode output on stderr.
///
/// Serializes to: `{"error": {"code": "...", "message": "...", ...extra}}`
#[derive(Debug, Clone, Serialize)]
pub struct JsonError {
    pub error: JsonErrorBody,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonErrorBody {
    pub code: String,
    pub message: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// The error type behind this crate's [`Result`].
///
/// The enum is `#[non_exhaustive]`: variants may be added without a
/// breaking change, so a `match` outside this crate needs a wildcard arm.
/// The first test below names every variant with a wildcard and compiles,
/// which proves the list is current; the second names the same variants
/// without the wildcard and does not compile, which is the attribute at
/// work. Add a line to both when adding a variant.
///
/// ```
/// use ia_core::IaError;
/// fn classify(e: &IaError) {
///     match e {
///         IaError::NotFound(_) => (),
///         IaError::ItemUnavailable { .. } => (),
///         IaError::Http { .. } => (),
///         IaError::SearchFailed { .. } => (),
///         IaError::RateLimited { .. } => (),
///         IaError::ChecksumMismatch { .. } => (),
///         IaError::SourceChecksumMismatch { .. } => (),
///         IaError::DiskFull { .. } => (),
///         IaError::NoDiskSpace { .. } => (),
///         IaError::ResumeFailed { .. } => (),
///         IaError::Config(_) => (),
///         IaError::Auth(_) => (),
///         IaError::MetadataWrite { .. } => (),
///         IaError::NoChanges { .. } => (),
///         IaError::LlmApi { .. } => (),
///         IaError::UpdateNoAsset { .. } => (),
///         IaError::UpdateApiError { .. } => (),
///         IaError::UpdateVerifyFailed { .. } => (),
///         IaError::UpdateBelowMinimum { .. } => (),
///         IaError::UpdateVersionNotFound { .. } => (),
///         IaError::UpdateChecksumMismatch { .. } => (),
///         IaError::UpdateChecksumMissing { .. } => (),
///         IaError::UpdateNotWritable { .. } => (),
///         IaError::UpdateReadOnlyFilesystem { .. } => (),
///         IaError::UpdateFolderLocked { .. } => (),
///         IaError::PathTraversal { .. } => (),
///         IaError::DownloadTooLarge { .. } => (),
///         IaError::DownloadSizeMismatch { .. } => (),
///         IaError::ServerSizeMismatch { .. } => (),
///         IaError::DownloadStalled { .. } => (),
///         IaError::RangeFailed { .. } => (),
///         IaError::UploadStalled { .. } => (),
///         IaError::UploadFailed { .. } => (),
///         IaError::SpamDetected { .. } => (),
///         IaError::CollectionNotFound { .. } => (),
///         IaError::InvalidIdentifier { .. } => (),
///         IaError::InvalidKey { .. } => (),
///         IaError::InvalidArgument(_) => (),
///         IaError::SpeedtestFailed { .. } => (),
///         IaError::Interrupted => (),
///         IaError::Csv(_) => (),
///         IaError::MissingRequiredMetadata { .. } => (),
///         IaError::CheckLimitFailed { .. } => (),
///         IaError::FileTooLarge { .. } => (),
///         IaError::EmptyUpload => (),
///         IaError::SymlinkSkipped { .. } => (),
///         IaError::MultipartAborted { .. } => (),
///         IaError::MultipartIncomplete { .. } => (),
///         IaError::SchemaFieldNotFound { .. } => (),
///         IaError::TaskSubmitFailed { .. } => (),
///         IaError::TaskRerunFailed { .. } => (),
///         IaError::TaskNotFound { .. } => (),
///         IaError::TaskTimeout { .. } => (),
///         IaError::AccountApi { .. } => (),
///         IaError::Network(_) => (),
///         IaError::Io(_) => (),
///         IaError::Json(_) => (),
///         _ => (),
///     }
/// }
/// ```
///
/// ```compile_fail,E0004
/// use ia_core::IaError;
/// fn classify(e: &IaError) {
///     match e {
///         IaError::NotFound(_) => (),
///         IaError::ItemUnavailable { .. } => (),
///         IaError::Http { .. } => (),
///         IaError::SearchFailed { .. } => (),
///         IaError::RateLimited { .. } => (),
///         IaError::ChecksumMismatch { .. } => (),
///         IaError::SourceChecksumMismatch { .. } => (),
///         IaError::DiskFull { .. } => (),
///         IaError::NoDiskSpace { .. } => (),
///         IaError::ResumeFailed { .. } => (),
///         IaError::Config(_) => (),
///         IaError::Auth(_) => (),
///         IaError::MetadataWrite { .. } => (),
///         IaError::NoChanges { .. } => (),
///         IaError::LlmApi { .. } => (),
///         IaError::UpdateNoAsset { .. } => (),
///         IaError::UpdateApiError { .. } => (),
///         IaError::UpdateVerifyFailed { .. } => (),
///         IaError::UpdateBelowMinimum { .. } => (),
///         IaError::UpdateVersionNotFound { .. } => (),
///         IaError::UpdateChecksumMismatch { .. } => (),
///         IaError::UpdateChecksumMissing { .. } => (),
///         IaError::UpdateNotWritable { .. } => (),
///         IaError::UpdateReadOnlyFilesystem { .. } => (),
///         IaError::UpdateFolderLocked { .. } => (),
///         IaError::PathTraversal { .. } => (),
///         IaError::DownloadTooLarge { .. } => (),
///         IaError::DownloadSizeMismatch { .. } => (),
///         IaError::ServerSizeMismatch { .. } => (),
///         IaError::DownloadStalled { .. } => (),
///         IaError::RangeFailed { .. } => (),
///         IaError::UploadStalled { .. } => (),
///         IaError::UploadFailed { .. } => (),
///         IaError::SpamDetected { .. } => (),
///         IaError::CollectionNotFound { .. } => (),
///         IaError::InvalidIdentifier { .. } => (),
///         IaError::InvalidKey { .. } => (),
///         IaError::InvalidArgument(_) => (),
///         IaError::SpeedtestFailed { .. } => (),
///         IaError::Interrupted => (),
///         IaError::Csv(_) => (),
///         IaError::MissingRequiredMetadata { .. } => (),
///         IaError::CheckLimitFailed { .. } => (),
///         IaError::FileTooLarge { .. } => (),
///         IaError::EmptyUpload => (),
///         IaError::SymlinkSkipped { .. } => (),
///         IaError::MultipartAborted { .. } => (),
///         IaError::MultipartIncomplete { .. } => (),
///         IaError::SchemaFieldNotFound { .. } => (),
///         IaError::TaskSubmitFailed { .. } => (),
///         IaError::TaskRerunFailed { .. } => (),
///         IaError::TaskNotFound { .. } => (),
///         IaError::TaskTimeout { .. } => (),
///         IaError::AccountApi { .. } => (),
///         IaError::Network(_) => (),
///         IaError::Io(_) => (),
///         IaError::Json(_) => (),
///     }
/// }
/// ```
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IaError {
    #[error("item not found: {0}")]
    NotFound(String),

    /// The Metadata API reports, with `extended_err=1`, that the item exists
    /// or once existed but cannot be served: for example `errcode` 101
    /// (creation pending), 102 (data node offline or not responding) or 104
    /// (deleted). `code` is `None` when the API sent only an `error` message;
    /// it documents that not every error has a code yet. Only 102 is
    /// retryable (see [`IaError::is_retryable`]).
    #[error("item unavailable: {identifier}: {message}{}", errcode_note(code))]
    ItemUnavailable {
        identifier: String,
        code: Option<u16>,
        message: String,
    },

    /// A non-success HTTP response. `retry_after` is the response's
    /// `Retry-After` header in seconds when it had one, so a loop that
    /// retries on the error can wait what the server asked instead of its
    /// own backoff (see [`IaError::retry_after`]).
    #[error("HTTP error {status}: {message}")]
    Http {
        status: u16,
        message: String,
        retry_after: Option<u64>,
    },

    /// A search API answered with a success status but reported an error
    /// in its body, or sent a body that is not JSON. The full-text search
    /// API answers a request it rejects (for example one without `q`) with
    /// HTTP 200 and `{"user_message": {"msg_type": "ERROR", "text": ...}}`;
    /// `message` is that text. A non-success status is [`IaError::Http`].
    /// Not retryable: a rejected request fails the same way again. That
    /// includes a non-JSON 200 such as a proxy's maintenance page, which
    /// may clear on its own; the caller decides whether to run the search
    /// again.
    #[error("search failed: {message}")]
    SearchFailed { status: u16, message: String },

    #[error("rate limited (retry after {retry_after}s)")]
    RateLimited { retry_after: u64 },

    /// The downloaded bytes do not hash to the md5 in the item's metadata.
    /// The bytes are kept at `kept` (`<name>.md5-mismatch`) so a corrupt
    /// transfer can be told from a bad source file or wrong metadata;
    /// nothing is left as `.part`, so a retry starts from byte 0. `kept` is
    /// `None` when the copy could not be kept (something the rename cannot
    /// replace sits at that path); the download was removed instead.
    #[error(
        "checksum mismatch for {file}: expected {expected}, got {actual}; {}",
        kept_note(.kept)
    )]
    ChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
        kept: Option<String>,
    },

    /// Two downloads in a row hashed to the same wrong md5. The transfer is
    /// not corrupting the data; the source file or its metadata is wrong,
    /// and downloading again cannot change that. The last copy is kept at
    /// `kept` (see [`IaError::ChecksumMismatch`] for `None`).
    #[error(
        "checksum mismatch for {file} twice in a row (expected {expected}, got {actual}): the \
         source file or its metadata is likely wrong; {}",
        kept_note(.kept)
    )]
    SourceChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
        kept: Option<String>,
    },

    #[error("disk full: {}", path.display())]
    DiskFull { path: PathBuf },

    #[error("all disks full — need {}, largest free: {}", format_bytes(*needed), format_bytes(*largest_free))]
    NoDiskSpace { needed: u64, largest_free: u64 },

    #[error("download resume failed for {file}: {reason}")]
    ResumeFailed { file: String, reason: String },

    #[error("config error: {0}")]
    Config(String),

    #[error("authentication required: {0}")]
    Auth(String),

    #[error("metadata write failed for {identifier}: {message}")]
    MetadataWrite { identifier: String, message: String },

    #[error("no changes for {identifier}: values already match current metadata")]
    NoChanges { identifier: String },

    #[error("LLM API error ({status}): {message}")]
    LlmApi { status: u16, message: String },

    #[error("no release asset found for target {target}")]
    UpdateNoAsset { target: String },

    #[error("update API error ({status}): {message}")]
    UpdateApiError { status: u16, message: String },

    #[error("update verification failed: expected {expected}, got {actual}")]
    UpdateVerifyFailed { expected: String, actual: String },

    #[error("version {version} is below minimum installable version ({minimum})")]
    UpdateBelowMinimum { version: String, minimum: String },

    #[error("version {version} not found")]
    UpdateVersionNotFound { version: String },

    /// The downloaded update asset does not hash to the value in the
    /// release's `SHA256SUMS`. Nothing was installed.
    #[error("checksum mismatch for {asset}: expected {expected}, got {actual}")]
    UpdateChecksumMismatch {
        asset: String,
        expected: String,
        actual: String,
    },

    /// A release that should carry `SHA256SUMS` has none, or has no line
    /// for this platform's asset. Nothing was installed.
    #[error("release v{version} has no SHA256SUMS line for {asset}")]
    UpdateChecksumMissing { version: String, asset: String },

    /// The update would replace `path`, the running binary (symlinks
    /// followed), but the user may not write in its folder `dir`. Checked
    /// before anything is downloaded; nothing was changed.
    #[error("cannot update {path}: no permission to write in {dir}")]
    UpdateNotWritable { dir: String, path: String },

    /// As [`IaError::UpdateNotWritable`], but the folder is on a read-only
    /// file system, so more rights do not help.
    #[error("cannot update {path}: {dir} is on a read-only file system")]
    UpdateReadOnlyFilesystem { dir: String, path: String },

    /// As [`IaError::UpdateNotWritable`], but the folder allows no changes
    /// at all (EPERM: locked or immutable), so more rights do not help.
    #[error("cannot update {path}: {dir} does not allow changes (it may be locked or immutable)")]
    UpdateFolderLocked { dir: String, path: String },

    #[error("path traversal blocked: {path} escapes destination directory {dest_dir}")]
    PathTraversal { path: String, dest_dir: String },

    #[error("download too large for {file}: expected {expected} bytes, received {received} bytes")]
    DownloadTooLarge {
        file: String,
        expected: u64,
        received: u64,
    },

    /// The body ended with a byte count that differs from the size in the
    /// item's metadata. The `.part` file is kept so a retry can resume it.
    #[error(
        "download size mismatch for {file}: expected {expected} bytes, received {received} bytes"
    )]
    DownloadSizeMismatch {
        file: String,
        expected: u64,
        received: u64,
    },

    /// The server and the item's metadata disagree about the file's length:
    /// a 206 or 416 response's `Content-Range` total differs from the
    /// metadata size, or the body ran past it. Retrying cannot reconcile the
    /// two, so this is permanent. On the `Content-Range` cases nothing is
    /// written; on the long-body case the oversize `.part` file is removed.
    #[error("server reports {server_size} bytes for {file} but item metadata says {metadata_size} bytes")]
    ServerSizeMismatch {
        file: String,
        metadata_size: u64,
        server_size: u64,
    },

    /// The stream fell below the `--min-speed` floor `stalls` times in a
    /// row and the stall budget (`--retries`) is spent: every stall but the
    /// last re-requested the file with `Range`, so `stalls` is one more than
    /// the retries. `observed_bytes_per_sec` is the last average measured.
    /// The `.part` is kept with every byte received so far.
    #[error(
        "download of {file} stalled {stalls} {}: {observed_bytes_per_sec} B/s over the last \
         {window_secs} s is below the --min-speed floor of {min_bytes_per_sec} B/s",
        if *.stalls == 1 { "time" } else { "times" }
    )]
    DownloadStalled {
        file: String,
        observed_bytes_per_sec: u64,
        min_bytes_per_sec: u64,
        window_secs: u64,
        stalls: usize,
    },

    /// One stream of a parallel download (#16) spent its `--retries` on the
    /// requests for one part of the file. `start` and `end` are the part's
    /// first and last byte (inclusive, as in a `Range` header), `attempts`
    /// counts the failed attempts, and `source` is the last failure. The
    /// `.part` file and its journal are kept, so a later run fetches only
    /// what is missing.
    #[error(
        "download of {file} failed on bytes {start}-{end} after {attempts} {}: {source}",
        if *.attempts == 1 { "attempt" } else { "attempts" }
    )]
    RangeFailed {
        file: String,
        start: u64,
        end: u64,
        attempts: usize,
        #[source]
        source: Box<IaError>,
    },

    /// An upload's connection kept dying until the retries were spent: the
    /// body send moved no bytes for `window_secs` (#38), or the request was
    /// sent (its body handed over in full, or, with no body, the request
    /// handed to the transport) and no answer came for `response_secs`
    /// (#40, #60). `stalls` counts every stall, so it is one more than the
    /// retries when every attempt stalled; `unanswered` counts the stalls
    /// that were an unanswered request.
    #[error(
        "upload of {identifier}/{key} stalled {stalls} {}: {}",
        if *.stalls == 1 { "time" } else { "times" },
        stall_detail(*.stalls, *.unanswered, *.window_secs, *.response_secs)
    )]
    UploadStalled {
        identifier: String,
        key: String,
        window_secs: u64,
        stalls: usize,
        response_secs: u64,
        unanswered: usize,
    },

    #[error("upload failed for {identifier}/{key}: {message}")]
    UploadFailed {
        identifier: String,
        key: String,
        message: String,
        /// HTTP status code, if the error came from an HTTP response.
        status: Option<u16>,
    },

    #[error("upload blocked: {identifier} appears to be spam")]
    SpamDetected { identifier: String },

    #[error("collection not found: {collection}")]
    CollectionNotFound { collection: String },

    #[error("invalid identifier '{identifier}': {reason}")]
    InvalidIdentifier { identifier: String, reason: String },

    /// A remote file name that does not name a file inside the item: it is
    /// empty, starts with `/`, or has a `.`, `..` or empty segment. Refused
    /// before any request is sent (see `upload::validate_key`).
    #[error(
        "invalid remote file name '{key}': {reason}; a remote name is a path inside the item, \
         with no leading '/' and no '.', '..' or empty segments"
    )]
    InvalidKey { key: String, reason: String },

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// A direction of `speedtest` produced no rate: the server's answers
    /// were not a bandwidth test, or it asked to wait too long, or no data
    /// moved before the deadline.
    #[error("{direction} test: {message}")]
    SpeedtestFailed { direction: String, message: String },

    /// The user stopped the command (Ctrl-C) before it finished.
    #[error("interrupted")]
    Interrupted,

    #[error("CSV error: {0}")]
    Csv(#[from] csv::Error),

    #[error("missing required metadata field: {field}")]
    MissingRequiredMetadata { field: String },

    #[error("check_limit request failed for {identifier}")]
    CheckLimitFailed { identifier: String },

    #[error("file too large: {} ({})", path.display(), format_bytes(*size))]
    FileTooLarge { path: PathBuf, size: u64 },

    #[error(
        "no files to upload — check that the specified paths exist and are not empty directories"
    )]
    EmptyUpload,

    #[error("symlink skipped: {}", path.display())]
    SymlinkSkipped { path: PathBuf },

    #[error("multipart upload aborted for {identifier}/{key}")]
    MultipartAborted { identifier: String, key: String },

    #[error("multipart upload incomplete for {identifier}/{key} (upload_id: {upload_id})")]
    MultipartIncomplete {
        identifier: String,
        key: String,
        upload_id: String,
    },

    #[error("schema field not found: {field}")]
    SchemaFieldNotFound { field: String },

    #[error("task submission failed: {message}")]
    TaskSubmitFailed { message: String },

    #[error("task rerun failed for task {task_id}: {message}")]
    TaskRerunFailed { task_id: u64, message: String },

    #[error("task log not found for task {task_id}")]
    TaskNotFound { task_id: u64 },

    #[error("timed out waiting for task {task_id} after {elapsed}s")]
    TaskTimeout { task_id: u64, elapsed: u64 },

    /// The account API (`/services/xauthn/`) answered, but not with what was
    /// asked: an error body, an empty or missing `values` object, a body that
    /// is not JSON, an account other than the one looked up, a missing field
    /// the action needs, or a refused lock or unlock. `account` is the value
    /// the caller passed. See [`crate::account`].
    #[error("account API error for {account}: {message}")]
    AccountApi { account: String, message: String },

    #[error(transparent)]
    Network(#[from] reqwest_middleware::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// The tail of an item-unavailable message: the API's `errcode`, if any.
fn errcode_note(code: &Option<u16>) -> String {
    match code {
        Some(code) => format!(" (errcode {code})"),
        None => String::new(),
    }
}

/// The tail of a checksum-mismatch message: where the download was kept,
/// or that it could not be.
fn kept_note(kept: &Option<String>) -> String {
    match kept {
        Some(path) => format!("kept the download at {path}"),
        None => "the download could not be kept and was removed".to_string(),
    }
}

pub type Result<T> = std::result::Result<T, IaError>;

/// Format a full error chain, walking `.source()` to capture all causes.
///
/// reqwest errors often hide the useful detail in a chained cause:
/// `IaError::Network` is `#[error(transparent)]`, so its `to_string()` renders
/// only `"error decoding response body"`. The underlying cause
/// (e.g. `"error reading a body from connection: unexpected EOF"`) lives in
/// `source()` and is otherwise lost.
///
/// Produces `"<top>: <cause1>: <cause2>"`.
pub fn format_error_chain(err: &dyn std::error::Error) -> String {
    let mut chain = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let cause_str = cause.to_string();
        // Avoid duplicating segments when a transparent wrapper repeats its
        // inner message (thiserror's `#[error(transparent)]` can surface the
        // same string at two levels of the chain).
        if !chain.ends_with(&cause_str) {
            chain.push_str(": ");
            chain.push_str(&cause_str);
        }
        source = cause.source();
    }
    chain
}

/// Why an upload stalled, for [`IaError::UploadStalled`] and the multipart
/// part message: the dead-send rule, the unanswered-request rule, or both with
/// their counts.
pub(crate) fn stall_detail(
    stalls: usize,
    unanswered: usize,
    window_secs: u64,
    response_secs: u64,
) -> String {
    let dead_sends = stalls.saturating_sub(unanswered);
    if unanswered == 0 {
        format!("no bytes were sent for {window_secs} s")
    } else if dead_sends == 0 {
        format!("no answer came within {response_secs} s after the request was sent")
    } else {
        format!(
            "{dead_sends} {} moved no bytes for {window_secs} s and {unanswered} {} not come within {response_secs} s after the request was sent",
            if dead_sends == 1 { "send" } else { "sends" },
            if unanswered == 1 { "answer did" } else { "answers did" }
        )
    }
}

impl IaError {
    /// Whether this error indicates a disk-full condition.
    ///
    /// Checks both the explicit `DiskFull` variant and I/O errors with
    /// `ErrorKind::StorageFull`.
    pub fn is_disk_full(&self) -> bool {
        match self {
            IaError::DiskFull { .. } => true,
            IaError::Io(e) => e.kind() == std::io::ErrorKind::StorageFull,
            IaError::Csv(e) => {
                matches!(e.kind(), csv::ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::StorageFull)
            }
            _ => false,
        }
    }

    /// Whether this error is transient and worth retrying.
    ///
    /// Returns `false` for permanent failures (access denied, not found, config
    /// errors, disk full) where retrying would just waste time.
    /// Returns `true` for transient failures (server errors, network issues,
    /// rate limits, checksum mismatches) that may succeed on retry.
    ///
    /// Retryable is not the same as safe to replay. A 5xx is transient, but
    /// the server may have applied a write before failing the response, so
    /// resending a metadata patch or a task submission can apply it twice.
    /// Callers deciding whether to resend a *non-idempotent* request need
    /// that judgement separately; this answers only whether the failure looks
    /// temporary.
    pub fn is_retryable(&self) -> bool {
        match self {
            // HTTP 4xx client errors are permanent (except 429 rate-limit)
            IaError::Http { status, .. } => *status == 429 || *status >= 500,
            // The server rejected the request; the same request fails again.
            IaError::SearchFailed { .. } => false,
            // Transient — may succeed on retry
            IaError::RateLimited { .. } => true,
            IaError::Network(_) => true,
            // I/O: only genuinely transient kinds are worth retrying.
            // Everything else (NotFound, PermissionDenied, InvalidInput,
            // StorageFull, ...) is permanent — retry loops would spin to
            // exhaustion and bury the real error.
            IaError::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::NetworkUnreachable
            ),
            IaError::ChecksumMismatch { .. } => true,
            // The same wrong md5 twice: the source is wrong, not the wire.
            IaError::SourceChecksumMismatch { .. } => false,
            IaError::ResumeFailed { .. } => true,
            // LLM API errors: retry on 429/5xx, not on 4xx
            IaError::LlmApi { status, .. } => *status == 429 || *status >= 500,
            // Update errors: API errors retry on 5xx, others are permanent
            IaError::UpdateApiError { status, .. } => *status == 429 || *status >= 500,
            IaError::UpdateNoAsset { .. } => false,
            IaError::UpdateVerifyFailed { .. } => false,
            IaError::UpdateBelowMinimum { .. } => false,
            IaError::UpdateVersionNotFound { .. } => false,
            IaError::UpdateChecksumMismatch { .. } => false,
            IaError::UpdateChecksumMissing { .. } => false,
            IaError::UpdateNotWritable { .. } => false,
            IaError::UpdateReadOnlyFilesystem { .. } => false,
            IaError::UpdateFolderLocked { .. } => false,
            // Security — never retry
            IaError::PathTraversal { .. } => false,
            IaError::DownloadTooLarge { .. } => false,
            // A short transfer resumes from .part; a server/metadata
            // disagreement about the file's size will not change on retry.
            IaError::DownloadSizeMismatch { .. } => true,
            IaError::ServerSizeMismatch { .. } => false,
            // The stall budget was `--retries`; starting the file over would
            // only spend it again against the same slow server.
            IaError::DownloadStalled { .. } => false,
            // Likewise: the stream's budget was `--retries`.
            IaError::RangeFailed { .. } => false,
            IaError::UploadStalled { .. } => false,
            // Upload errors
            IaError::UploadFailed { .. } => false, // terminal — retry logic is in single.rs
            IaError::SpamDetected { .. } => false, // permanent
            IaError::CollectionNotFound { .. } => false,
            IaError::InvalidIdentifier { .. } => false,
            IaError::InvalidKey { .. } => false,
            IaError::InvalidArgument(_) => false,
            IaError::SpeedtestFailed { .. } => false,
            IaError::Interrupted => false,
            IaError::Csv(_) => false,
            IaError::MissingRequiredMetadata { .. } => false,
            IaError::CheckLimitFailed { .. } => true, // conservative: treat as overloaded
            IaError::FileTooLarge { .. } => false,
            IaError::EmptyUpload => false,
            IaError::SymlinkSkipped { .. } => false,
            IaError::MultipartAborted { .. } => false,
            IaError::MultipartIncomplete { .. } => false,
            IaError::SchemaFieldNotFound { .. } => false,
            // Task errors — permanent (API-level rejections)
            IaError::TaskSubmitFailed { .. } => false,
            IaError::TaskRerunFailed { .. } => false,
            IaError::TaskNotFound { .. } => false,
            IaError::TaskTimeout { .. } => false,
            // The account API answered; the same request gets the same answer.
            IaError::AccountApi { .. } => false,
            // 102: data node offline or not responding. 101 (creation
            // pending), 104 (deleted) and the rest will not change within a
            // retry budget.
            IaError::ItemUnavailable { code, .. } => *code == Some(102),
            // Permanent — retrying won't help
            IaError::NotFound(_) => false,
            IaError::Auth(_) => false,
            IaError::Config(_) => false,
            IaError::DiskFull { .. } => false,
            IaError::NoDiskSpace { .. } => false,
            IaError::MetadataWrite { .. } => false,
            IaError::NoChanges { .. } => false,
            IaError::Json(_) => false,
        }
    }

    /// The server's `Retry-After`, in seconds, when this error came from a
    /// response that carried one: an [`IaError::Http`] with the header, or
    /// an [`IaError::RateLimited`]. A retry loop sleeps this instead of its
    /// computed backoff when it is `Some`.
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            IaError::Http { retry_after, .. } => *retry_after,
            IaError::RateLimited { retry_after } => Some(*retry_after),
            _ => None,
        }
    }

    /// Convert this error into a structured `JsonError` for `--json` mode.
    pub fn to_json_error(&self) -> JsonError {
        let mut extra = serde_json::Map::new();
        let code = match self {
            IaError::NotFound(id) => {
                extra.insert("identifier".into(), id.clone().into());
                "not_found"
            }
            IaError::ItemUnavailable {
                identifier, code, ..
            } => {
                extra.insert("identifier".into(), identifier.clone().into());
                if let Some(code) = code {
                    extra.insert("errcode".into(), (*code).into());
                }
                "item_unavailable"
            }
            IaError::Http {
                status,
                retry_after,
                ..
            } => {
                extra.insert("status".into(), (*status).into());
                if let Some(secs) = retry_after {
                    extra.insert("retry_after".into(), (*secs).into());
                }
                "http_error"
            }
            IaError::SearchFailed { status, .. } => {
                extra.insert("status".into(), (*status).into());
                "search_failed"
            }
            IaError::RateLimited { retry_after } => {
                extra.insert("retry_after".into(), (*retry_after).into());
                "rate_limited"
            }
            IaError::ChecksumMismatch {
                file,
                expected,
                actual,
                kept,
            } => {
                extra.insert("file".into(), file.clone().into());
                extra.insert("expected".into(), expected.clone().into());
                extra.insert("actual".into(), actual.clone().into());
                if let Some(kept) = kept {
                    extra.insert("kept".into(), kept.clone().into());
                }
                "checksum_mismatch"
            }
            IaError::SourceChecksumMismatch {
                file,
                expected,
                actual,
                kept,
            } => {
                extra.insert("file".into(), file.clone().into());
                extra.insert("expected".into(), expected.clone().into());
                extra.insert("actual".into(), actual.clone().into());
                if let Some(kept) = kept {
                    extra.insert("kept".into(), kept.clone().into());
                }
                "source_checksum_mismatch"
            }
            IaError::DiskFull { path } => {
                extra.insert("path".into(), path.display().to_string().into());
                "disk_full"
            }
            IaError::NoDiskSpace {
                needed,
                largest_free,
            } => {
                extra.insert("needed".into(), (*needed).into());
                extra.insert("largest_free".into(), (*largest_free).into());
                "no_disk_space"
            }
            IaError::ResumeFailed { file, reason } => {
                extra.insert("file".into(), file.clone().into());
                extra.insert("reason".into(), reason.clone().into());
                "resume_failed"
            }
            IaError::Config(_) => "config_error",
            IaError::Auth(_) => "auth_error",
            IaError::MetadataWrite { identifier, .. } => {
                extra.insert("identifier".into(), identifier.clone().into());
                "metadata_write"
            }
            IaError::NoChanges { identifier } => {
                extra.insert("identifier".into(), identifier.clone().into());
                "no_changes"
            }
            IaError::LlmApi { status, .. } => {
                extra.insert("status".into(), (*status).into());
                "llm_api"
            }
            IaError::UpdateNoAsset { target } => {
                extra.insert("target".into(), target.clone().into());
                "update_no_asset"
            }
            IaError::UpdateApiError { status, .. } => {
                extra.insert("status".into(), (*status).into());
                "update_api_error"
            }
            IaError::UpdateVerifyFailed { expected, actual } => {
                extra.insert("expected".into(), expected.clone().into());
                extra.insert("actual".into(), actual.clone().into());
                "update_verify_failed"
            }
            IaError::UpdateBelowMinimum { version, minimum } => {
                extra.insert("version".into(), version.clone().into());
                extra.insert("minimum".into(), minimum.clone().into());
                "update_below_minimum"
            }
            IaError::UpdateVersionNotFound { version } => {
                extra.insert("version".into(), version.clone().into());
                "update_version_not_found"
            }
            IaError::UpdateChecksumMismatch {
                asset,
                expected,
                actual,
            } => {
                extra.insert("asset".into(), asset.clone().into());
                extra.insert("expected".into(), expected.clone().into());
                extra.insert("actual".into(), actual.clone().into());
                "update_checksum_mismatch"
            }
            IaError::UpdateChecksumMissing { version, asset } => {
                extra.insert("version".into(), version.clone().into());
                extra.insert("asset".into(), asset.clone().into());
                "update_checksum_missing"
            }
            IaError::UpdateNotWritable { dir, path } => {
                extra.insert("dir".into(), dir.clone().into());
                extra.insert("path".into(), path.clone().into());
                "update_not_writable"
            }
            IaError::UpdateReadOnlyFilesystem { dir, path } => {
                extra.insert("dir".into(), dir.clone().into());
                extra.insert("path".into(), path.clone().into());
                "update_read_only_filesystem"
            }
            IaError::UpdateFolderLocked { dir, path } => {
                extra.insert("dir".into(), dir.clone().into());
                extra.insert("path".into(), path.clone().into());
                "update_folder_locked"
            }
            IaError::PathTraversal { path, dest_dir } => {
                extra.insert("path".into(), path.clone().into());
                extra.insert("dest_dir".into(), dest_dir.clone().into());
                "path_traversal"
            }
            IaError::DownloadTooLarge {
                file,
                expected,
                received,
            } => {
                extra.insert("file".into(), file.clone().into());
                extra.insert("expected".into(), (*expected).into());
                extra.insert("received".into(), (*received).into());
                "download_too_large"
            }
            IaError::DownloadSizeMismatch {
                file,
                expected,
                received,
            } => {
                extra.insert("file".into(), file.clone().into());
                extra.insert("expected".into(), (*expected).into());
                extra.insert("received".into(), (*received).into());
                "download_size_mismatch"
            }
            IaError::ServerSizeMismatch {
                file,
                metadata_size,
                server_size,
            } => {
                extra.insert("file".into(), file.clone().into());
                extra.insert("metadata_size".into(), (*metadata_size).into());
                extra.insert("server_size".into(), (*server_size).into());
                "server_size_mismatch"
            }
            IaError::DownloadStalled {
                file,
                observed_bytes_per_sec,
                min_bytes_per_sec,
                window_secs,
                stalls,
            } => {
                extra.insert("file".into(), file.clone().into());
                extra.insert(
                    "observed_bytes_per_sec".into(),
                    (*observed_bytes_per_sec).into(),
                );
                extra.insert("min_bytes_per_sec".into(), (*min_bytes_per_sec).into());
                extra.insert("window_secs".into(), (*window_secs).into());
                extra.insert("stalls".into(), (*stalls as u64).into());
                "download_stalled"
            }
            IaError::RangeFailed {
                file,
                start,
                end,
                attempts,
                ..
            } => {
                extra.insert("file".into(), file.clone().into());
                extra.insert("start".into(), (*start).into());
                extra.insert("end".into(), (*end).into());
                extra.insert("attempts".into(), (*attempts as u64).into());
                "range_failed"
            }
            IaError::UploadStalled {
                identifier,
                key,
                window_secs,
                stalls,
                response_secs,
                unanswered,
            } => {
                extra.insert("identifier".into(), identifier.clone().into());
                extra.insert("key".into(), key.clone().into());
                extra.insert("window_secs".into(), (*window_secs).into());
                extra.insert("stalls".into(), (*stalls).into());
                extra.insert("response_secs".into(), (*response_secs).into());
                extra.insert("unanswered".into(), (*unanswered).into());
                "upload_stalled"
            }
            IaError::UploadFailed {
                identifier,
                key,
                status,
                ..
            } => {
                extra.insert("identifier".into(), identifier.clone().into());
                extra.insert("key".into(), key.clone().into());
                if let Some(code) = status {
                    extra.insert("status".into(), (*code).into());
                }
                "upload_failed"
            }
            IaError::SpamDetected { identifier } => {
                extra.insert("identifier".into(), identifier.clone().into());
                "spam_detected"
            }
            IaError::CollectionNotFound { collection } => {
                extra.insert("collection".into(), collection.clone().into());
                "collection_not_found"
            }
            IaError::InvalidIdentifier { identifier, reason } => {
                extra.insert("identifier".into(), identifier.clone().into());
                extra.insert("reason".into(), reason.clone().into());
                "invalid_identifier"
            }
            IaError::InvalidKey { key, reason } => {
                extra.insert("key".into(), key.clone().into());
                extra.insert("reason".into(), reason.clone().into());
                "invalid_key"
            }
            IaError::InvalidArgument(_) => "invalid_argument",
            IaError::SpeedtestFailed { direction, .. } => {
                extra.insert("direction".into(), direction.clone().into());
                "speedtest_failed"
            }
            IaError::Interrupted => "interrupted",
            IaError::Csv(_) => "csv_error",
            IaError::MissingRequiredMetadata { field } => {
                extra.insert("field".into(), field.clone().into());
                "missing_required_metadata"
            }
            IaError::CheckLimitFailed { identifier } => {
                extra.insert("identifier".into(), identifier.clone().into());
                "check_limit_failed"
            }
            IaError::FileTooLarge { path, size } => {
                extra.insert("path".into(), path.display().to_string().into());
                extra.insert("size".into(), (*size).into());
                "file_too_large"
            }
            IaError::EmptyUpload => "empty_upload",
            IaError::SymlinkSkipped { path } => {
                extra.insert("path".into(), path.display().to_string().into());
                "symlink_skipped"
            }
            IaError::MultipartAborted { identifier, key } => {
                extra.insert("identifier".into(), identifier.clone().into());
                extra.insert("key".into(), key.clone().into());
                "multipart_aborted"
            }
            IaError::MultipartIncomplete {
                identifier,
                key,
                upload_id,
            } => {
                extra.insert("identifier".into(), identifier.clone().into());
                extra.insert("key".into(), key.clone().into());
                extra.insert("upload_id".into(), upload_id.clone().into());
                "multipart_incomplete"
            }
            IaError::SchemaFieldNotFound { field } => {
                extra.insert("field".into(), field.clone().into());
                "schema_field_not_found"
            }
            IaError::TaskSubmitFailed { .. } => "task_submit_failed",
            IaError::TaskRerunFailed { task_id, .. } => {
                extra.insert("task_id".into(), (*task_id).into());
                "task_rerun_failed"
            }
            IaError::TaskNotFound { task_id } => {
                extra.insert("task_id".into(), (*task_id).into());
                "task_not_found"
            }
            IaError::TaskTimeout { task_id, elapsed } => {
                extra.insert("task_id".into(), (*task_id).into());
                extra.insert("elapsed_secs".into(), (*elapsed).into());
                "task_timeout"
            }
            IaError::AccountApi { account, .. } => {
                extra.insert("account".into(), account.clone().into());
                "account_api_error"
            }
            IaError::Network(_) => "network",
            IaError::Io(_) => "io",
            IaError::Json(_) => "json_parse",
        };

        JsonError {
            error: JsonErrorBody {
                code: code.to_string(),
                message: self.to_string(),
                extra,
            },
        }
    }
}

/// Write a structured JSON error to stderr. For use when `--json` is active.
pub fn write_json_error(err: &IaError) {
    let json_err = err.to_json_error();
    if let Ok(s) = serde_json::to_string(&json_err) {
        eprintln!("{}", s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_found_displays_identifier() {
        let err = IaError::NotFound("nasa".to_string());
        assert_eq!(err.to_string(), "item not found: nasa");
    }

    #[test]
    fn format_error_chain_single_error() {
        let err = IaError::NotFound("nasa".to_string());
        let chain = format_error_chain(&err);
        assert_eq!(chain, "item not found: nasa");
    }

    #[test]
    fn format_error_chain_walks_sources() {
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "unexpected EOF during chunk size line")
            }
        }
        impl std::error::Error for Inner {}

        #[derive(Debug)]
        struct Middle(Inner);
        impl std::fmt::Display for Middle {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "error reading a body from connection")
            }
        }
        impl std::error::Error for Middle {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        #[derive(Debug)]
        struct Top(Middle);
        impl std::fmt::Display for Top {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "error decoding response body")
            }
        }
        impl std::error::Error for Top {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let err = Top(Middle(Inner));
        assert_eq!(
            format_error_chain(&err),
            "error decoding response body: error reading a body from connection: unexpected EOF during chunk size line",
        );
    }

    #[test]
    fn format_error_chain_deduplicates_transparent_wrappers() {
        // A `#[error(transparent)]` wrapper reports its source's Display as
        // its own, so walking the chain would duplicate the segment without
        // dedup. Simulate that shape.
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "error decoding response body")
            }
        }
        impl std::error::Error for Inner {}

        #[derive(Debug)]
        struct Transparent(Inner);
        impl std::fmt::Display for Transparent {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "error decoding response body") // same as inner
            }
        }
        impl std::error::Error for Transparent {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let err = Transparent(Inner);
        assert_eq!(format_error_chain(&err), "error decoding response body");
    }

    #[test]
    fn http_error_displays_status_and_message() {
        let err = IaError::Http {
            status: 503,
            message: "Service Unavailable".to_string(),
            retry_after: None,
        };
        assert_eq!(err.to_string(), "HTTP error 503: Service Unavailable");
    }

    #[test]
    fn checksum_mismatch_displays_details() {
        let err = IaError::ChecksumMismatch {
            file: "photo.jpg".to_string(),
            expected: "abc123".to_string(),
            actual: "def456".to_string(),
            kept: Some("/dl/item/photo.jpg.md5-mismatch".to_string()),
        };
        let msg = err.to_string();
        assert!(msg.contains("photo.jpg"), "{msg}");
        assert!(msg.contains("abc123"), "{msg}");
        assert!(msg.contains("def456"), "{msg}");
        assert!(
            msg.contains("kept the download at /dl/item/photo.jpg.md5-mismatch"),
            "{msg}"
        );
    }

    #[test]
    fn checksum_mismatch_says_when_the_copy_could_not_be_kept() {
        let err = IaError::ChecksumMismatch {
            file: "photo.jpg".to_string(),
            expected: "abc123".to_string(),
            actual: "def456".to_string(),
            kept: None,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("the download could not be kept and was removed"),
            "{msg}"
        );
        assert!(!msg.contains("kept the download at"), "{msg}");
        let v = parse_json_error(&err);
        assert!(v["error"].get("kept").is_none(), "{v}");
    }

    // -- md5 mismatch handling (#14) --

    fn source_mismatch() -> IaError {
        IaError::SourceChecksumMismatch {
            file: "disk.img".into(),
            expected: "1a2b".into(),
            actual: "9f8e".into(),
            kept: Some("/dl/big-item/disk.img.md5-mismatch".into()),
        }
    }

    #[test]
    fn source_checksum_mismatch_is_not_retryable() {
        assert!(!source_mismatch().is_retryable());
    }

    #[test]
    fn source_checksum_mismatch_displays_details() {
        let msg = source_mismatch().to_string();
        assert!(msg.contains("disk.img"), "{msg}");
        assert!(msg.contains("twice in a row"), "{msg}");
        assert!(msg.contains("1a2b"), "{msg}");
        assert!(msg.contains("9f8e"), "{msg}");
        assert!(
            msg.contains("source file or its metadata is likely wrong"),
            "{msg}"
        );
        assert!(
            msg.contains("kept the download at /dl/big-item/disk.img.md5-mismatch"),
            "{msg}"
        );
    }

    #[test]
    fn json_source_checksum_mismatch() {
        let v = parse_json_error(&source_mismatch());
        assert_eq!(v["error"]["code"], "source_checksum_mismatch");
        assert_eq!(v["error"]["file"], "disk.img");
        assert_eq!(v["error"]["expected"], "1a2b");
        assert_eq!(v["error"]["actual"], "9f8e");
        assert_eq!(v["error"]["kept"], "/dl/big-item/disk.img.md5-mismatch");
    }

    #[test]
    fn io_error_converts() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file missing");
        let ia_err: IaError = io_err.into();
        assert!(matches!(ia_err, IaError::Io(_)));
    }

    #[test]
    fn auth_error_displays_message() {
        let err = IaError::Auth("S3 credentials required".to_string());
        assert_eq!(
            err.to_string(),
            "authentication required: S3 credentials required"
        );
    }

    #[test]
    fn metadata_write_error_displays_details() {
        let err = IaError::MetadataWrite {
            identifier: "nasa".to_string(),
            message: "no changes to xml".to_string(),
        };
        assert!(err.to_string().contains("nasa"));
        assert!(err.to_string().contains("no changes to xml"));
    }

    // -- JSON error serialization tests --

    fn parse_json_error(err: &IaError) -> serde_json::Value {
        let json_err = err.to_json_error();
        let s = serde_json::to_string(&json_err).unwrap();
        serde_json::from_str(&s).unwrap()
    }

    #[test]
    fn json_error_has_wrapper_shape() {
        let err = IaError::Config("bad value".into());
        let v = parse_json_error(&err);
        assert!(v.get("error").is_some(), "must have top-level 'error' key");
        assert!(v["error"].get("code").is_some());
        assert!(v["error"].get("message").is_some());
    }

    #[test]
    fn json_not_found() {
        let err = IaError::NotFound("nasa".into());
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "not_found");
        assert_eq!(v["error"]["identifier"], "nasa");
        assert!(v["error"]["message"].as_str().unwrap().contains("nasa"));
    }

    #[test]
    fn item_unavailable_displays_message_and_code() {
        let err = IaError::ItemUnavailable {
            identifier: "some-item".into(),
            code: Some(101),
            message: "item is pending creation".into(),
        };
        assert_eq!(
            err.to_string(),
            "item unavailable: some-item: item is pending creation (errcode 101)"
        );
    }

    #[test]
    fn item_unavailable_without_code_omits_it() {
        let err = IaError::ItemUnavailable {
            identifier: "some-item".into(),
            code: None,
            message: "something went wrong".into(),
        };
        assert_eq!(
            err.to_string(),
            "item unavailable: some-item: something went wrong"
        );
    }

    #[test]
    fn search_failed_display_json_and_not_retryable() {
        let err = IaError::SearchFailed {
            status: 200,
            message: "the parameter q is required".into(),
        };
        assert_eq!(
            err.to_string(),
            "search failed: the parameter q is required"
        );
        assert!(!err.is_retryable());
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "search_failed");
        assert_eq!(v["error"]["status"], 200);
        assert_eq!(
            v["error"]["message"],
            "search failed: the parameter q is required"
        );
    }

    #[test]
    fn json_item_unavailable() {
        let err = IaError::ItemUnavailable {
            identifier: "some-item".into(),
            code: Some(104),
            message: "item was deleted".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "item_unavailable");
        assert_eq!(v["error"]["identifier"], "some-item");
        assert_eq!(v["error"]["errcode"], 104);
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("item was deleted"));

        let no_code = IaError::ItemUnavailable {
            identifier: "some-item".into(),
            code: None,
            message: "x".into(),
        };
        assert!(parse_json_error(&no_code)["error"].get("errcode").is_none());
    }

    #[test]
    fn item_unavailable_retries_only_errcode_102() {
        let with = |code| IaError::ItemUnavailable {
            identifier: "some-item".into(),
            code,
            message: "x".into(),
        };
        assert!(with(Some(102)).is_retryable());
        assert!(!with(Some(101)).is_retryable());
        assert!(!with(Some(104)).is_retryable());
        assert!(!with(Some(999)).is_retryable());
        assert!(!with(None).is_retryable());
    }

    #[test]
    fn json_http_error() {
        let err = IaError::Http {
            status: 503,
            message: "Service Unavailable".into(),
            retry_after: None,
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "http_error");
        assert_eq!(v["error"]["status"], 503);
        assert!(v["error"]["message"].as_str().unwrap().contains("503"));
    }

    #[test]
    fn json_rate_limited() {
        let err = IaError::RateLimited { retry_after: 30 };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "rate_limited");
        assert_eq!(v["error"]["retry_after"], 30);
    }

    /// An HTTP error that came with a Retry-After header carries it, so a
    /// loop retrying on the error object can honor it; the JSON form shows
    /// it the way `rate_limited` does, and omits it when there was none.
    #[test]
    fn http_error_carries_retry_after() {
        let err = IaError::Http {
            status: 503,
            message: "Service Unavailable".into(),
            retry_after: Some(7),
        };
        assert_eq!(err.retry_after(), Some(7));
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "http_error");
        assert_eq!(v["error"]["retry_after"], 7);
    }

    #[test]
    fn http_error_without_retry_after_has_none_and_no_json_key() {
        let err = IaError::Http {
            status: 503,
            message: "Service Unavailable".into(),
            retry_after: None,
        };
        assert_eq!(err.retry_after(), None);
        let v = parse_json_error(&err);
        assert!(v["error"].get("retry_after").is_none());
    }

    #[test]
    fn retry_after_reads_rate_limited_too() {
        assert_eq!(
            IaError::RateLimited { retry_after: 3 }.retry_after(),
            Some(3)
        );
        assert_eq!(IaError::NotFound("x".into()).retry_after(), None);
    }

    #[test]
    fn json_checksum_mismatch() {
        let err = IaError::ChecksumMismatch {
            file: "photo.jpg".into(),
            expected: "abc123".into(),
            actual: "def456".into(),
            kept: Some("photo.jpg.md5-mismatch".into()),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "checksum_mismatch");
        assert_eq!(v["error"]["file"], "photo.jpg");
        assert_eq!(v["error"]["expected"], "abc123");
        assert_eq!(v["error"]["actual"], "def456");
        assert_eq!(v["error"]["kept"], "photo.jpg.md5-mismatch");
    }

    #[test]
    fn json_disk_full() {
        let err = IaError::DiskFull {
            path: PathBuf::from("/mnt/data"),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "disk_full");
        assert_eq!(v["error"]["path"], "/mnt/data");
    }

    #[test]
    fn json_no_disk_space() {
        let err = IaError::NoDiskSpace {
            needed: 1048576,
            largest_free: 512000,
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "no_disk_space");
        assert_eq!(v["error"]["needed"], 1048576);
    }

    #[test]
    fn json_resume_failed() {
        let err = IaError::ResumeFailed {
            file: "big.zip".into(),
            reason: "size changed".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "resume_failed");
        assert_eq!(v["error"]["file"], "big.zip");
        assert_eq!(v["error"]["reason"], "size changed");
    }

    #[test]
    fn json_config_error() {
        let err = IaError::Config("bad value".into());
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "config_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("bad value"));
    }

    #[test]
    fn json_auth_error() {
        let err = IaError::Auth("credentials required".into());
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "auth_error");
    }

    #[test]
    fn json_metadata_write() {
        let err = IaError::MetadataWrite {
            identifier: "nasa".into(),
            message: "no changes".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "metadata_write");
        assert_eq!(v["error"]["identifier"], "nasa");
    }

    #[test]
    fn json_io_error() {
        let err: IaError = std::io::Error::new(std::io::ErrorKind::NotFound, "file missing").into();
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "io");
    }

    #[test]
    fn json_json_parse_error() {
        let err: IaError = serde_json::from_str::<serde_json::Value>("not json")
            .unwrap_err()
            .into();
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "json_parse");
    }

    #[test]
    fn write_json_error_produces_valid_json() {
        let err = IaError::NotFound("test-item".into());
        // write_json_error writes to stderr; verify the serialization is valid
        let json_err = err.to_json_error();
        let s = serde_json::to_string(&json_err).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error"]["code"], "not_found");
        assert_eq!(v["error"]["identifier"], "test-item");
    }

    // -- is_retryable tests --

    #[test]
    fn http_403_is_not_retryable() {
        let err = IaError::Http {
            status: 403,
            message: "Forbidden".into(),
            retry_after: None,
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn http_401_is_not_retryable() {
        let err = IaError::Http {
            status: 401,
            message: "Unauthorized".into(),
            retry_after: None,
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn http_404_is_not_retryable() {
        let err = IaError::Http {
            status: 404,
            message: "Not Found".into(),
            retry_after: None,
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn http_410_is_not_retryable() {
        let err = IaError::Http {
            status: 410,
            message: "Gone".into(),
            retry_after: None,
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn http_500_is_retryable() {
        let err = IaError::Http {
            status: 500,
            message: "Internal Server Error".into(),
            retry_after: None,
        };
        assert!(err.is_retryable());
    }

    #[test]
    fn http_503_is_retryable() {
        let err = IaError::Http {
            status: 503,
            message: "Service Unavailable".into(),
            retry_after: None,
        };
        assert!(err.is_retryable());
    }

    #[test]
    fn http_429_is_retryable() {
        let err = IaError::Http {
            status: 429,
            message: "Too Many Requests".into(),
            retry_after: None,
        };
        assert!(err.is_retryable());
    }

    #[test]
    fn not_found_error_is_not_retryable() {
        let err = IaError::NotFound("nasa".into());
        assert!(!err.is_retryable());
    }

    #[test]
    fn auth_error_is_not_retryable() {
        let err = IaError::Auth("credentials required".into());
        assert!(!err.is_retryable());
    }

    #[test]
    fn permanent_io_error_kinds_are_not_retryable() {
        use std::io::ErrorKind;
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidInput,
            ErrorKind::InvalidData,
            ErrorKind::AlreadyExists,
            ErrorKind::StorageFull,
            ErrorKind::Unsupported,
            ErrorKind::ReadOnlyFilesystem,
        ] {
            let err = IaError::Io(std::io::Error::new(kind, "test"));
            assert!(
                !err.is_retryable(),
                "{kind:?} is permanent — retrying cannot succeed"
            );
        }
    }

    #[test]
    fn transient_io_error_kinds_are_retryable() {
        use std::io::ErrorKind;
        for kind in [
            ErrorKind::Interrupted,
            ErrorKind::TimedOut,
            ErrorKind::WouldBlock,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionRefused,
            ErrorKind::NotConnected,
            ErrorKind::BrokenPipe,
            ErrorKind::UnexpectedEof,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkUnreachable,
        ] {
            let err = IaError::Io(std::io::Error::new(kind, "test"));
            assert!(
                err.is_retryable(),
                "{kind:?} is transient — retry may succeed"
            );
        }
    }

    #[test]
    fn config_error_is_not_retryable() {
        let err = IaError::Config("bad value".into());
        assert!(!err.is_retryable());
    }

    #[test]
    fn disk_full_is_not_retryable() {
        let err = IaError::DiskFull {
            path: PathBuf::from("/mnt/data"),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn io_storage_full_is_not_retryable() {
        let err = IaError::Io(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "no space",
        ));
        assert!(!err.is_retryable());
    }

    #[test]
    fn io_other_is_retryable() {
        let err = IaError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        assert!(err.is_retryable());
    }

    #[test]
    fn network_error_is_retryable() {
        // Construct a Network error variant; it's always retryable regardless of inner value
        let err = IaError::Http {
            status: 502,
            message: "Bad Gateway".into(),
            retry_after: None,
        };
        // 5xx through Http is retryable (proxy for network issues reaching server)
        assert!(err.is_retryable());
    }

    #[test]
    fn io_error_is_retryable() {
        let err: IaError = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset").into();
        assert!(err.is_retryable());
    }

    #[test]
    fn checksum_mismatch_is_retryable() {
        let err = IaError::ChecksumMismatch {
            file: "photo.jpg".into(),
            expected: "abc".into(),
            actual: "def".into(),
            kept: Some("photo.jpg.md5-mismatch".into()),
        };
        assert!(err.is_retryable());
    }

    #[test]
    fn update_no_asset_displays_target() {
        let err = IaError::UpdateNoAsset {
            target: "aarch64-apple-darwin".into(),
        };
        assert!(err.to_string().contains("aarch64-apple-darwin"));
    }

    #[test]
    fn update_api_error_displays_status() {
        let err = IaError::UpdateApiError {
            status: 403,
            message: "rate limited".into(),
        };
        assert!(err.to_string().contains("403"));
    }

    #[test]
    fn update_verify_failed_displays_versions() {
        let err = IaError::UpdateVerifyFailed {
            expected: "0.4.4".into(),
            actual: "0.4.3".into(),
        };
        assert!(err.to_string().contains("0.4.4"));
        assert!(err.to_string().contains("0.4.3"));
    }

    #[test]
    fn json_update_no_asset() {
        let err = IaError::UpdateNoAsset {
            target: "aarch64-apple-darwin".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "update_no_asset");
        assert_eq!(v["error"]["target"], "aarch64-apple-darwin");
    }

    #[test]
    fn json_update_api_error() {
        let err = IaError::UpdateApiError {
            status: 403,
            message: "rate limited".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "update_api_error");
        assert_eq!(v["error"]["status"], 403);
    }

    #[test]
    fn json_update_verify_failed() {
        let err = IaError::UpdateVerifyFailed {
            expected: "0.4.4".into(),
            actual: "0.4.3".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "update_verify_failed");
        assert_eq!(v["error"]["expected"], "0.4.4");
        assert_eq!(v["error"]["actual"], "0.4.3");
    }

    #[test]
    fn update_errors_are_not_retryable() {
        assert!(!IaError::UpdateNoAsset { target: "x".into() }.is_retryable());
        assert!(!IaError::UpdateVerifyFailed {
            expected: "a".into(),
            actual: "b".into(),
        }
        .is_retryable());
    }

    #[test]
    fn update_api_error_retryable_on_5xx() {
        assert!(IaError::UpdateApiError {
            status: 500,
            message: "error".into(),
        }
        .is_retryable());
        assert!(!IaError::UpdateApiError {
            status: 403,
            message: "forbidden".into(),
        }
        .is_retryable());
    }

    // -- UpdateBelowMinimum tests --

    #[test]
    fn update_below_minimum_displays_versions() {
        let err = IaError::UpdateBelowMinimum {
            version: "0.3.0".into(),
            minimum: "0.6.0".into(),
        };
        assert!(err.to_string().contains("0.3.0"));
        assert!(err.to_string().contains("0.6.0"));
    }

    #[test]
    fn json_update_below_minimum() {
        let err = IaError::UpdateBelowMinimum {
            version: "0.3.0".into(),
            minimum: "0.6.0".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "update_below_minimum");
        assert_eq!(v["error"]["version"], "0.3.0");
        assert_eq!(v["error"]["minimum"], "0.6.0");
    }

    #[test]
    fn update_below_minimum_is_not_retryable() {
        let err = IaError::UpdateBelowMinimum {
            version: "0.3.0".into(),
            minimum: "0.6.0".into(),
        };
        assert!(!err.is_retryable());
    }

    // -- UpdateVersionNotFound tests --

    #[test]
    fn update_version_not_found_displays_version() {
        let err = IaError::UpdateVersionNotFound {
            version: "99.99.99".into(),
        };
        assert!(err.to_string().contains("99.99.99"));
    }

    #[test]
    fn json_update_version_not_found() {
        let err = IaError::UpdateVersionNotFound {
            version: "99.99.99".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "update_version_not_found");
        assert_eq!(v["error"]["version"], "99.99.99");
    }

    #[test]
    fn update_version_not_found_is_not_retryable() {
        let err = IaError::UpdateVersionNotFound {
            version: "99.99.99".into(),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn update_checksum_mismatch_displays_asset_and_digests() {
        let err = IaError::UpdateChecksumMismatch {
            asset: "ia-x86_64-unknown-linux-musl".into(),
            expected: "aaaa".into(),
            actual: "bbbb".into(),
        };
        let text = err.to_string();
        assert!(text.contains("ia-x86_64-unknown-linux-musl"));
        assert!(text.contains("aaaa"));
        assert!(text.contains("bbbb"));
    }

    #[test]
    fn json_update_checksum_mismatch() {
        let err = IaError::UpdateChecksumMismatch {
            asset: "ia-x86_64-unknown-linux-musl".into(),
            expected: "aaaa".into(),
            actual: "bbbb".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "update_checksum_mismatch");
        assert_eq!(v["error"]["asset"], "ia-x86_64-unknown-linux-musl");
        assert_eq!(v["error"]["expected"], "aaaa");
        assert_eq!(v["error"]["actual"], "bbbb");
    }

    #[test]
    fn update_checksum_missing_displays_version_and_asset() {
        let err = IaError::UpdateChecksumMissing {
            version: "0.23.0".into(),
            asset: "ia-x86_64-unknown-linux-musl".into(),
        };
        let text = err.to_string();
        assert!(text.contains("v0.23.0"));
        assert!(text.contains("ia-x86_64-unknown-linux-musl"));
    }

    #[test]
    fn json_update_checksum_missing() {
        let err = IaError::UpdateChecksumMissing {
            version: "0.23.0".into(),
            asset: "ia-x86_64-unknown-linux-musl".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "update_checksum_missing");
        assert_eq!(v["error"]["version"], "0.23.0");
        assert_eq!(v["error"]["asset"], "ia-x86_64-unknown-linux-musl");
    }

    #[test]
    fn update_checksum_errors_are_not_retryable() {
        assert!(!IaError::UpdateChecksumMismatch {
            asset: "a".into(),
            expected: "b".into(),
            actual: "c".into(),
        }
        .is_retryable());
        assert!(!IaError::UpdateChecksumMissing {
            version: "0.23.0".into(),
            asset: "a".into(),
        }
        .is_retryable());
    }

    // -- Upload error tests --

    #[test]
    fn upload_failed_displays_details() {
        let err = IaError::UploadFailed {
            identifier: "my-item".into(),
            key: "file.pdf".into(),
            message: "connection reset".into(),
            status: None,
        };
        assert!(err.to_string().contains("my-item"));
        assert!(err.to_string().contains("file.pdf"));
    }

    #[test]
    fn spam_detected_is_not_retryable() {
        let err = IaError::SpamDetected {
            identifier: "spam-item".into(),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn collection_not_found_is_not_retryable() {
        let err = IaError::CollectionNotFound {
            collection: "nonexistent".into(),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn invalid_identifier_is_not_retryable() {
        let err = IaError::InvalidIdentifier {
            identifier: "!!!".into(),
            reason: "invalid characters".into(),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn missing_required_metadata_is_not_retryable() {
        let err = IaError::MissingRequiredMetadata {
            field: "mediatype".into(),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn check_limit_failed_is_retryable() {
        let err = IaError::CheckLimitFailed {
            identifier: "my-item".into(),
        };
        assert!(err.is_retryable());
    }

    #[test]
    fn json_upload_failed() {
        let err = IaError::UploadFailed {
            identifier: "my-item".into(),
            key: "file.pdf".into(),
            message: "connection reset".into(),
            status: None,
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "upload_failed");
        assert_eq!(v["error"]["identifier"], "my-item");
        assert_eq!(v["error"]["key"], "file.pdf");
    }

    #[test]
    fn json_spam_detected() {
        let err = IaError::SpamDetected {
            identifier: "spam-item".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "spam_detected");
    }

    #[test]
    fn json_collection_not_found() {
        let err = IaError::CollectionNotFound {
            collection: "nonexistent".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "collection_not_found");
        assert_eq!(v["error"]["collection"], "nonexistent");
    }

    #[test]
    fn json_invalid_identifier() {
        let err = IaError::InvalidIdentifier {
            identifier: "!!!".into(),
            reason: "invalid characters".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "invalid_identifier");
        assert_eq!(v["error"]["identifier"], "!!!");
    }

    #[test]
    fn json_missing_required_metadata() {
        let err = IaError::MissingRequiredMetadata {
            field: "mediatype".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "missing_required_metadata");
        assert_eq!(v["error"]["field"], "mediatype");
    }

    #[test]
    fn upload_failed_is_not_retryable() {
        let err = IaError::UploadFailed {
            identifier: "my-item".into(),
            key: "file.pdf".into(),
            message: "connection reset".into(),
            status: None,
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn file_too_large_is_not_retryable() {
        let err = IaError::FileTooLarge {
            path: PathBuf::from("/tmp/huge.bin"),
            size: 999_999_999_999,
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn json_file_too_large() {
        let err = IaError::FileTooLarge {
            path: PathBuf::from("/tmp/huge.bin"),
            size: 999_999_999_999,
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "file_too_large");
        assert_eq!(v["error"]["path"], "/tmp/huge.bin");
        assert_eq!(v["error"]["size"], 999_999_999_999u64);
    }

    #[test]
    fn empty_upload_is_not_retryable() {
        let err = IaError::EmptyUpload;
        assert!(!err.is_retryable());
    }

    #[test]
    fn json_empty_upload() {
        let err = IaError::EmptyUpload;
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "empty_upload");
    }

    #[test]
    fn symlink_skipped_is_not_retryable() {
        let err = IaError::SymlinkSkipped {
            path: PathBuf::from("/tmp/link"),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn schema_field_not_found_is_not_retryable() {
        let err = IaError::SchemaFieldNotFound {
            field: "nonexistent".into(),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn json_schema_field_not_found() {
        let err = IaError::SchemaFieldNotFound {
            field: "nonexistent".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "schema_field_not_found");
        assert_eq!(v["error"]["field"], "nonexistent");
    }

    #[test]
    fn json_symlink_skipped() {
        let err = IaError::SymlinkSkipped {
            path: PathBuf::from("/tmp/link"),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "symlink_skipped");
        assert_eq!(v["error"]["path"], "/tmp/link");
    }

    #[test]
    fn multipart_aborted_displays_details() {
        let err = IaError::MultipartAborted {
            identifier: "my-item".into(),
            key: "file.zip".into(),
        };
        assert!(err.to_string().contains("my-item"));
        assert!(err.to_string().contains("file.zip"));
        assert!(!err.is_retryable());
    }

    #[test]
    fn multipart_incomplete_displays_details() {
        let err = IaError::MultipartIncomplete {
            identifier: "my-item".into(),
            key: "file.zip".into(),
            upload_id: "abc123".into(),
        };
        assert!(err.to_string().contains("my-item"));
        assert!(err.to_string().contains("file.zip"));
        assert!(!err.is_retryable());
    }

    #[test]
    fn json_multipart_aborted() {
        let err = IaError::MultipartAborted {
            identifier: "my-item".into(),
            key: "file.zip".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "multipart_aborted");
        assert_eq!(v["error"]["identifier"], "my-item");
        assert_eq!(v["error"]["key"], "file.zip");
    }

    #[test]
    fn json_multipart_incomplete() {
        let err = IaError::MultipartIncomplete {
            identifier: "my-item".into(),
            key: "file.zip".into(),
            upload_id: "abc123".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "multipart_incomplete");
        assert_eq!(v["error"]["identifier"], "my-item");
        assert_eq!(v["error"]["upload_id"], "abc123");
    }

    // -- Task error tests --

    #[test]
    fn task_submit_failed_is_not_retryable() {
        let err = IaError::TaskSubmitFailed {
            message: "denied".into(),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn task_rerun_failed_is_not_retryable() {
        let err = IaError::TaskRerunFailed {
            task_id: 123,
            message: "not error state".into(),
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn task_not_found_is_not_retryable() {
        let err = IaError::TaskNotFound { task_id: 123 };
        assert!(!err.is_retryable());
    }

    // -- is_disk_full tests --

    #[test]
    fn is_disk_full_for_disk_full_variant() {
        let err = IaError::DiskFull {
            path: PathBuf::from("/mnt/data"),
        };
        assert!(err.is_disk_full());
    }

    #[test]
    fn is_disk_full_for_io_storage_full() {
        let err = IaError::Io(std::io::Error::new(std::io::ErrorKind::StorageFull, ""));
        assert!(err.is_disk_full());
    }

    #[test]
    fn is_disk_full_for_other_io_error() {
        let err = IaError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, ""));
        assert!(!err.is_disk_full());
    }

    #[test]
    fn is_disk_full_for_non_io_error() {
        let err = IaError::NotFound("x".into());
        assert!(!err.is_disk_full());
    }

    #[test]
    fn json_task_submit_failed() {
        let err = IaError::TaskSubmitFailed {
            message: "denied".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "task_submit_failed");
    }

    #[test]
    fn json_task_rerun_failed() {
        let err = IaError::TaskRerunFailed {
            task_id: 123,
            message: "not error state".into(),
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "task_rerun_failed");
        assert_eq!(v["error"]["task_id"], 123);
    }

    #[test]
    fn json_task_not_found() {
        let err = IaError::TaskNotFound { task_id: 123 };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "task_not_found");
        assert_eq!(v["error"]["task_id"], 123);
    }

    // -- size mismatch variants (#12) --

    #[test]
    fn download_size_mismatch_is_retryable() {
        let err = IaError::DownloadSizeMismatch {
            file: "disk.img".into(),
            expected: 32,
            received: 20,
        };
        assert!(err.is_retryable());
    }

    #[test]
    fn server_size_mismatch_is_not_retryable() {
        let err = IaError::ServerSizeMismatch {
            file: "disk.img".into(),
            metadata_size: 40,
            server_size: 30,
        };
        assert!(!err.is_retryable());
    }

    #[test]
    fn download_size_mismatch_displays_both_sizes() {
        let err = IaError::DownloadSizeMismatch {
            file: "disk.img".into(),
            expected: 32,
            received: 20,
        };
        let msg = err.to_string();
        assert!(msg.contains("disk.img"), "{msg}");
        assert!(msg.contains("32"), "{msg}");
        assert!(msg.contains("20"), "{msg}");
    }

    #[test]
    fn server_size_mismatch_displays_both_sizes() {
        let err = IaError::ServerSizeMismatch {
            file: "disk.img".into(),
            metadata_size: 40,
            server_size: 30,
        };
        let msg = err.to_string();
        assert!(msg.contains("disk.img"), "{msg}");
        assert!(msg.contains("40"), "{msg}");
        assert!(msg.contains("30"), "{msg}");
    }

    #[test]
    fn json_download_size_mismatch() {
        let err = IaError::DownloadSizeMismatch {
            file: "disk.img".into(),
            expected: 32,
            received: 20,
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "download_size_mismatch");
        assert_eq!(v["error"]["file"], "disk.img");
        assert_eq!(v["error"]["expected"], 32);
        assert_eq!(v["error"]["received"], 20);
    }

    #[test]
    fn json_server_size_mismatch() {
        let err = IaError::ServerSizeMismatch {
            file: "disk.img".into(),
            metadata_size: 40,
            server_size: 30,
        };
        let v = parse_json_error(&err);
        assert_eq!(v["error"]["code"], "server_size_mismatch");
        assert_eq!(v["error"]["file"], "disk.img");
        assert_eq!(v["error"]["metadata_size"], 40);
        assert_eq!(v["error"]["server_size"], 30);
    }

    // -- stall detection (#11) --

    fn stalled() -> IaError {
        IaError::DownloadStalled {
            file: "disk.img".into(),
            observed_bytes_per_sec: 512,
            min_bytes_per_sec: 10240,
            window_secs: 60,
            stalls: 5,
        }
    }

    #[test]
    fn download_stalled_is_not_retryable() {
        // The stall budget was the retries; the outer loop must not start
        // the file over.
        assert!(!stalled().is_retryable());
    }

    #[test]
    fn download_stalled_displays_details() {
        let msg = stalled().to_string();
        assert!(msg.contains("disk.img"), "{msg}");
        assert!(msg.contains("stalled 5 times"), "{msg}");
        assert!(msg.contains("512 B/s"), "{msg}");
        assert!(msg.contains("60 s"), "{msg}");
        assert!(msg.contains("--min-speed"), "{msg}");
        assert!(msg.contains("10240 B/s"), "{msg}");
    }

    #[test]
    fn download_stalled_uses_the_singular_for_one_stall() {
        let err = IaError::DownloadStalled {
            file: "disk.img".into(),
            observed_bytes_per_sec: 0,
            min_bytes_per_sec: 10240,
            window_secs: 60,
            stalls: 1,
        };
        let msg = err.to_string();
        assert!(msg.contains("stalled 1 time:"), "{msg}");
        assert!(!msg.contains("1 times"), "{msg}");
    }

    // -- UploadStalled (#38, fixed rule after #41) --

    fn upload_stalled(stalls: usize) -> IaError {
        upload_stalled_with(stalls, 0)
    }

    fn upload_stalled_with(stalls: usize, unanswered: usize) -> IaError {
        IaError::UploadStalled {
            identifier: "item".into(),
            key: "big.iso".into(),
            window_secs: 60,
            stalls,
            response_secs: 120,
            unanswered,
        }
    }

    #[test]
    fn upload_stalled_displays_details() {
        let msg = upload_stalled(5).to_string();
        assert_eq!(
            msg,
            "upload of item/big.iso stalled 5 times: no bytes were sent for 60 s"
        );
    }

    /// #40: every stall an unanswered body names the response wait; a mix
    /// names both rules with their counts.
    #[test]
    fn upload_stalled_names_the_unanswered_request() {
        assert_eq!(
            upload_stalled_with(3, 3).to_string(),
            "upload of item/big.iso stalled 3 times: no answer came within 120 s after the request was sent"
        );
        assert_eq!(
            upload_stalled_with(3, 1).to_string(),
            "upload of item/big.iso stalled 3 times: 2 sends moved no bytes for 60 s and 1 answer did not come within 120 s after the request was sent"
        );
        assert_eq!(
            upload_stalled_with(3, 2).to_string(),
            "upload of item/big.iso stalled 3 times: 1 send moved no bytes for 60 s and 2 answers did not come within 120 s after the request was sent"
        );
        assert_eq!(
            upload_stalled_with(1, 1).to_string(),
            "upload of item/big.iso stalled 1 time: no answer came within 120 s after the request was sent"
        );
    }

    #[test]
    fn upload_stalled_uses_the_singular_for_one_stall() {
        let msg = upload_stalled(1).to_string();
        assert!(msg.contains("stalled 1 time:"), "{msg}");
        assert!(!msg.contains("1 times"), "{msg}");
    }

    #[test]
    fn upload_stalled_is_not_retryable() {
        assert!(!upload_stalled(2).is_retryable());
    }

    #[test]
    fn json_upload_stalled() {
        let v = parse_json_error(&upload_stalled(2));
        assert_eq!(v["error"]["code"], "upload_stalled");
        assert_eq!(v["error"]["identifier"], "item");
        assert_eq!(v["error"]["key"], "big.iso");
        assert_eq!(v["error"]["window_secs"], 60);
        assert_eq!(v["error"]["stalls"], 2);
        assert_eq!(v["error"]["response_secs"], 120);
        assert_eq!(v["error"]["unanswered"], 0);
        assert!(v["error"].get("min_bytes_per_sec").is_none());
    }

    /// The variant must not grow the error: clippy's result_large_err
    /// draws the line at 128 bytes for a Result's Err, and S3Failure boxes
    /// an IaError that was 104 bytes when this was written.
    #[test]
    fn upload_stalled_does_not_grow_the_error() {
        assert!(std::mem::size_of::<IaError>() <= 104);
    }

    #[test]
    fn json_download_stalled() {
        let v = parse_json_error(&stalled());
        assert_eq!(v["error"]["code"], "download_stalled");
        assert_eq!(v["error"]["file"], "disk.img");
        assert_eq!(v["error"]["observed_bytes_per_sec"], 512);
        assert_eq!(v["error"]["min_bytes_per_sec"], 10240);
        assert_eq!(v["error"]["window_secs"], 60);
        assert_eq!(v["error"]["stalls"], 5);
    }

    fn range_failed(attempts: usize) -> IaError {
        IaError::RangeFailed {
            file: "disk.img".into(),
            start: 67108864,
            end: 134217727,
            attempts,
            source: Box::new(IaError::Http {
                status: 503,
                message: "Service Unavailable".into(),
                retry_after: Some(5),
            }),
        }
    }

    #[test]
    fn range_failed_is_not_retryable() {
        // The stream's budget was the retries; the outer loop must not
        // start the file over and spend it again.
        assert!(!range_failed(6).is_retryable());
        // The cause's Retry-After was spent by the stream.
        assert_eq!(range_failed(6).retry_after(), None);
    }

    #[test]
    fn range_failed_displays_the_range_and_the_cause() {
        let msg = range_failed(6).to_string();
        assert_eq!(
            msg,
            "download of disk.img failed on bytes 67108864-134217727 after 6 attempts: \
             HTTP error 503: Service Unavailable"
        );
        assert!(range_failed(1).to_string().contains("after 1 attempt:"));
    }

    #[test]
    fn range_failed_chain_does_not_repeat_the_cause() {
        let err = range_failed(2);
        assert_eq!(format_error_chain(&err), err.to_string());
    }

    #[test]
    fn json_range_failed() {
        let v = parse_json_error(&range_failed(6));
        assert_eq!(v["error"]["code"], "range_failed");
        assert_eq!(v["error"]["file"], "disk.img");
        assert_eq!(v["error"]["start"], 67108864u64);
        assert_eq!(v["error"]["end"], 134217727u64);
        assert_eq!(v["error"]["attempts"], 6);
    }
}
