# Restructuring ia-core for a desktop front end

Date: 2026-12-18. Status: plan for discussion; no code yet. Code references are to `main` at `3fa4291` (0.36.0).

A desktop front end, in a separate repository, will link `ia-core` as a library. A review of `ia-core` for that purpose (2026-12-16, at `05e4096`, kept with the front end's planning documents) listed what such an app cannot do without. This plan designs the first three items from it, says where the app layer should live, sketches the later items, and orders the work into pull requests. The confirmed bugs from the same review are filed as ordinary issues and are not part of this plan.

Rules for every step: `ia-cli` moves onto each new API in the same pull request, so the command-line tool is the first user and its tests cover the new code. Additive changes come first; the breaking changes are gathered into one release with migration notes. `ia-core` is not published to crates.io (`publish = false`); library users take it from a git tag, and a breaking change is signalled by the minor version and the `ia-core` section of `docs/releases/<version>.md`.

## What the code shows, where it differs from the review

Each claim this plan relies on was re-read at `3fa4291`. Line numbers moved since the review; current ones are used below.

- **Only some public types are `#[non_exhaustive]`.** `DownloadOpts`, `UploadOpts`, `IaError`, `UploadStatus`, `Multipart` and `ItemGroup` are. `DownloadProgress` and `DownloadStatus` (`download/mod.rs:305`, `:315`), `FileDownloadResult`, `ItemDownloadResult`, `BatchDownloadResult`, `UploadResult`, `UploadProgress` and `UploadProgressStatus` (`upload/types.rs:371`, `:438`, `:453`) are not. A new variant or field on any of these breaks users. The review's statement that an event sink can be added without breaking users holds only for a new field on the options structs.
- **Downloads already have a run-wide stop.** `DownloadOpts::stop` (`download/mod.rs:249`) is a public `RateLimiter`; `RateLimiter::stop` (`rate_limit.rs:60`) is public. Once stopped, no new download request is sent, retry waits end, requests already sent finish, and unfinished files are counted in `ItemDownloadResult::files_stopped`. A slot wait does not end: `acquire_on` (`download/slots.rs:705`) never looks at the stop, so a request waits until a slot frees and is then not sent (`download/mod.rs:645`). `IaError::Interrupted` marks both this stop and a Ctrl-C: its doc comment (`error.rs:435`) names only Ctrl-C, and `ia-cli speedtest` reports it on Ctrl-C (`commands/speedtest.rs:95`). It exists for the 429 rule, not for a person pressing Cancel, and it does not end a body stream in progress. The review's "download has neither" is true of cancel and pause as a person means them.
- **Range streams already stop cleanly.** `run_streams` (`download/parallel.rs:1051`) tells the other streams to stop through a `watch` channel when one fails; each records its progress in the `.part.json` journal and ends. Cancel can use the same path.
- **Upload already reports some waits.** `UploadProgressStatus` has `Retrying` and `WaitingRateLimit`. `report_backoff` in `upload/retry.rs` sends `WaitingRateLimit` after a 429 or 503 and `Retrying` otherwise (`:484-488`); the single PUT's own loop sends `Retrying` (`upload/single.rs:306`, `:447`, `:528`) and `WaitingRateLimit` (`:284`, and `:722` in `poll_check_limit`). They carry neither the wait's length nor the attempt number. Downloads report no wait at all.
- **Byte progress steps differ.** Downloads report every 256 KiB (`download/mod.rs:1657`, `PROGRESS_STEP` in `download/parallel.rs`); a single PUT reports after every 64 KiB read (`CHUNK_SIZE`, `upload/progress_body.rs:11`); a multipart upload reports only at the start of each 100 MiB part.
- **Hashing is announced but not measured.** Uploads send `Verifying` before hashing (`upload/single.rs:122`, `upload/multipart.rs:955`); downloads send `Verifying` around their md5 passes. No event reports how far a hash has got. Hashing runs in `spawn_blocking` (`upload/checksum.rs:169`, `:315`), so dropping the caller's future does not stop it.
- **`IaError` is not `Clone`** (it holds `reqwest_middleware::Error`, `std::io::Error`, `csv::Error`). `DownloadStatus` derives `Clone` and `PartialEq`, and `UploadProgressStatus` derives `PartialEq` and `Eq`, so `Failed(IaError)` is impossible as written; a shared, comparable wrapper is needed.
- **Today's failure strings are `to_string()`** of the error (`download/mod.rs:2583`, `upload/item.rs:473`, `upload/batch.rs:386`), not `format_error_chain`. Some have no `IaError` behind them: "disk full (aborted)" (`download/mod.rs:2510`), "task panic: …" (`:2617`), the case-only name clash (`:2472`) and the working-path refusal (`:1316`).
- **`UploadStatus` derives `Serialize`** with `#[serde(tag = "status", content = "detail")]`, but `ia-cli upload --json` never prints a `Failed` that way: it writes failures to stderr by hand as `{"error": {"code": "upload_failed", "message": …, "identifier": …, "key": …}}` (`commands/upload.rs:1874-1884`); only other results go through `serde_json::to_string` (`:1889`).
- **Batch validation** joins its findings into one `IaError::Config` string in three places (`upload/batch.rs:576`, `:705`, `:775`). `validate_batch` (`:592`) stops at the first stage that refuses anything. `ItemGroup` keeps only `first_row`; spreadsheet records carry no column positions, only lowercased header names. The review is right.
- **The six displays** are `DownloadDisplay` (`output.rs:254`), `BatchDisplay` (`:402`), `UploadDisplay` (`:1009`), `UploadBatchDisplay` (`:1161`), the download dashboard's `TuiState` (`tui/app.rs:72`) and the upload dashboard's `UploadTuiState` (`tui/upload_app.rs:165`). None gets an "item finished" event: `UploadBatchDisplay` and `UploadTuiState::update` (`tui/upload_app.rs:313-324`) decide an item is done when its file count reaches the expected number (the upload dashboard falls back to the returned `Result`, `:838-855`), and the download dashboard sets it from the returned `Result`.
- **Download dashboard has no pause.** `TuiState::paused` is `#[allow(dead_code)]`; only the upload dashboard toggles a pause flag.
- **Messages that name flags**, in returned errors (not only logs): `IaError::DownloadStalled` (`error.rs:348`, `--min-speed`), the key clash in `upload/item.rs:790` (`--keep-directories`, `--remote-dir`), the multipart failures in `upload/multipart.rs:1247`, `:1283`, `:1467` (`ia-cli upload cleanup … --abort`, `ia-cli tasks`), `collection.rs:142`, `:190` (`--image`, `--collection`), `metadata/write.rs:303` (`--append-list`), the working-path refusal (`download/mod.rs:2187`, `--destdir`), `IaError::Auth` from `client.rs:576` and `account.rs:310` (`ia-cli config login`) and `account.rs:331` (`ia-cli account`). `files.rs:27`, `:37` (`--glob`, `--exclude`) are in `validate_filter`, which returns a `String`, not an `IaError`.

Not settled by reading, and to be checked in the step that relies on it: that IA-S3 keeps nothing of a PUT that did not finish (server behaviour), and that `tokio_util::sync::CancellationToken` needs no extra `tokio-util` feature.

## 1. The first three library items

### 1a. Cancellation and pause for downloads and uploads

**Proposed API.** A new module `ia_core::control` with one handle type. It wraps `tokio_util::sync::CancellationToken`, which is already compiled into the tree through `reqwest` and `h2` (`tokio-util 0.7.20`); `ia-core` would name it as a direct dependency (open question 1). The wrapper keeps `tokio-util` out of `ia-core`'s public signatures.

```rust
/// Cancels and pauses the transfers that hold it. Clones share one state.
#[derive(Clone, Debug, Default)]
pub struct Control { /* private */ }

impl Control {
    pub fn new() -> Self;
    /// A control cancelled or paused whenever `self` is, and on its own too:
    /// one per item lets a caller cancel or pause a single item.
    pub fn child(&self) -> Control;
    pub fn cancel(&self);
    pub fn is_cancelled(&self) -> bool;
    pub async fn cancelled(&self);
    pub fn pause(&self);
    pub fn resume(&self);
    /// Whether this control or any of its parents is paused.
    pub fn is_paused(&self) -> bool;
    /// Wait until nothing above is paused; at once if cancelled.
    pub async fn wait_while_paused(&self);
}
```

Additive fields (both option structs are `#[non_exhaustive]`), plus a new error variant (`IaError` is `#[non_exhaustive]`) and a new upload status (`UploadStatus` is `#[non_exhaustive]`):

```rust
pub struct DownloadOpts { /* … */ pub control: Control }
pub struct UploadOpts   { /* … */ pub control: Control }
impl UploadOptsBuilder { pub fn control(self, control: Control) -> Self; }

pub enum IaError { /* … */
    /// The caller cancelled the transfer through its `Control`.
    Cancelled,
}
pub enum UploadStatus { /* … */ Cancelled }
```

`IaError::Interrupted` keeps its present uses (the 429 stop, and `ia-cli speedtest`'s Ctrl-C) and its doc comment is corrected to name both, so a caller can tell "the server stopped the run" from "you cancelled it". Moving speedtest's Ctrl-C to `Cancelled` is left for the breaking release.

**What cancel does to downloads.**

- `download_item_with_metadata` keeps its file tasks in a `tokio::task::JoinSet` instead of the `Vec` of `JoinHandle`s (`download/mod.rs:2459`), so dropping the item's future aborts them. `JoinSet` returns tasks in the order they finish, so each task returns its file's index and results are put back in the item's file order, as today (`:2482`, `:2610`). Each task races `control.cancelled()` against its semaphore wait and its download.
- A file not yet started is not started. A slot wait (`ServerSlots::acquire_on`, which today ignores even the 429 stop) and a retry wait (`with_retries`, `parallel::Budget::after_failed_request`) end at once.
- A single-stream body in progress: the stream loop in `download_file` (`download/mod.rs:1620`) gets a third `select!` arm. On cancel it stops reading, flushes what it has written, and returns `IaError::Cancelled`. The `.part` stays a contiguous prefix with no journal, which is what the next run's resume expects.
- Range streams: cancel sends on the existing stop channel in `run_streams`. Each stream records its progress in `<name>.part.json` and ends; the `.part` and the journal stay. Aborting a task without that step is also safe, because the journal only claims bytes already synced (`CHECKPOINT_BYTES`, 16 MiB per stream at most is fetched again).
- A cancelled file is left out of `ItemDownloadResult::results` and counted in `files_stopped`, as a file the 429 stop kept from finishing is today; its doc comment widens to say so. `download_item` returns `IaError::Cancelled` when cancelled before the item started. The file gets no job log line of its own, so a rerun resumes it. Its item does get one: `ia-cli`'s `write_item_joblog` (`commands/download.rs:1375`) writes "stopped: N file(s) not downloaded after a 429" whenever `files_stopped > 0`. `ItemDownloadResult` cannot gain a `files_cancelled` field without breaking users until PR 10, so until then `ia-cli`, which holds the `Control`, writes "cancelled" instead when `control.is_cancelled()`; PR 10 adds the field.

**What cancel does to uploads.**

- A single PUT in flight is dropped. IA-S3 stores nothing from a PUT that did not finish, so the next run sends the file whole.
- A multipart upload: the part in flight is dropped. The upload ID and its finished parts stay on IA. A later run that sends the file as multipart resumes them as it does after a crash: it lists the item's unfinished uploads for the key and checks their parts against the file (`upload/multipart.rs:1381`). `ia-cli upload cleanup` still discards them.
- Hashing stops: the hash loops in `upload/checksum.rs` take a cancel check and test it after each read.
- A multipart upload's key lock (`upload/key_lock.rs`; single PUTs take none) is released by its `Drop`. The wait for that lock runs in `spawn_blocking` (`key_lock.rs:120`), which a cancel cannot stop: the blocking thread would later take the lock and let it go without the unlink in `Drop`. PR 3 replaces the blocking wait with a non-blocking try-lock loop (`fs4` offers one) that checks the control between tries. A cancelled file gets `UploadStatus::Cancelled`, is not passed to `on_result` as failed, and gets no job log line; `upload_group_outcome` adds no failed results for an item ended by `Cancelled`.
- An item cancelled before its last uploaded file queues no derive, as an item that fails there does today. No local file is deleted under `delete_after_upload` unless its upload finished.

**What pause does.** Pause means: send no new request until resumed. What is already moving:

- Download, one stream: the stream stops as on cancel, keeps its `.part`, gives back its connection slot, waits, and on resume asks for the rest with `Range`. A retry is not spent. Holding a paused connection open would keep a server slot and invite the stall detector and server timeouts (open question 2).
- Download, range streams: each records its progress, gives back its slot, waits, and on resume takes parts from the queue again.
- Upload, single PUT: the file in flight finishes, then the item pauses. A PUT cannot resume, so stopping it would throw away what was sent (open question 3).
- Upload, multipart: the part in flight finishes; the next part waits.
- Hashing continues; it is local.
- Retry and rate-limit waits keep counting during a pause; the resend waits for resume.

`upload_item` and `upload_group` keep their `pause_flag: Option<Arc<AtomicBool>>` argument and honour it alongside `opts.control` until the breaking release (PR 11). `upload_batch` and `upload_groups`, which pass `None` today (`upload/batch.rs:149`), pause through `opts.control`.

**How ia-cli adopts it.**

- `ia-cli download`: the Ctrl-C watcher (`commands/download.rs:345`) calls `control.cancel()` on the first press and waits up to a fixed few seconds for the download futures to return, so journals are recorded, then prints the summary and exits 130 as now. A second press exits at once, as now.
- Download dashboard: `p` pauses and resumes through `control`, as the upload dashboard does; `q` cancels.
- Upload dashboard: `p` uses `control` instead of the `AtomicBool`; `q` cancels in-flight uploads instead of waiting for them (`tui/upload_app.rs:739`).
- `ia-cli upload` without the dashboard gets the same Ctrl-C handling as download (open question 4).

**What changes for a library user.** Nothing breaks. New: `control` module, `DownloadOpts::control`, `UploadOpts::control`, `UploadOptsBuilder::control`, `IaError::Cancelled`, `UploadStatus::Cancelled`. Changed behaviour: dropping a `download_item` future now stops its files instead of leaving them running. A `match` on `UploadStatus` already needs a wildcard arm; `ia-cli`'s job log writer has one that logs an unknown status as an error (`commands/upload.rs:2176`) and gets an explicit arm.

**Tests** (all against `wiremock`, or a loopback listener for a body that stalls):

- Cancel mid-body, one stream: `.part` holds a prefix of the body, no journal; a second run sends `Range` from the `.part` length and ends with a matching md5.
- Cancel mid-body, ranges: the journal lists the finished parts; a second run asks only for the rest.
- Cancel during a slot wait and during a retry wait: the call returns within a test-time bound and the mock sees no further request. The slot-wait test is an `ia-core` unit test, since `ServerSlots::with_cap` is `#[cfg(test)] pub(crate)` (`download/slots.rs:576`).
- Results after a cancel keep the item's file order.
- Dropping a `download_item` future: the mock sees no request after the drop.
- Pause: with time paused, no request is sent while paused; resume continues with `Range`.
- Upload cancel mid-PUT: `UploadStatus::Cancelled`, no `on_result` failure, no job log line. Multipart cancel after part 1: the next run lists parts and sends from part 2. Hash cancel on a large sparse temporary file returns promptly.
- Upload pause: the next file or part is not sent while paused.
- `ia-cli`: dashboard key handling (existing test style in `tui/dashboard.rs`), and Ctrl-C exit code 130 with a summary.

**Out of scope.** Cancelling or pausing a single file (a per-file `Control` can come later through the same `child`); cancelling metadata, task and search calls (search streams already stop when dropped); a bandwidth limit.

### 1b. Progress events and one shared reducer

**Proposed API.** A new module `ia_core::progress`. Every new type is `#[non_exhaustive]`, so later additions do not break users.

```rust
/// Called inline on the transfer task: it must not block.
#[derive(Clone)]
pub struct EventSink(/* Arc<dyn Fn(&Event) + Send + Sync> */);
impl EventSink { pub fn new(f: impl Fn(&Event) + Send + Sync + 'static) -> Self; }
// A hand-written Debug, so DownloadOpts and UploadOpts keep deriving Debug.

#[derive(Debug, Clone)] #[non_exhaustive]
pub struct Event {
    pub direction: Direction,
    pub identifier: Arc<str>,
    /// File name in the item (download) or remote key (upload); None for item events.
    pub file: Option<Arc<str>>,
    pub kind: EventKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)] #[non_exhaustive]
pub enum Direction { Download, Upload }

#[derive(Debug, Clone)] #[non_exhaustive]
pub enum EventKind {
    ItemResolving,
    /// Every file the run will handle, so each is "queued" until it starts.
    ItemListed { files: Arc<[ListedFile]> },
    ItemFinished(ItemOutcome),
    WaitingForSlot { server: String },
    Hashing { done: u64, total: u64, purpose: HashPurpose },
    /// `offset` is where this attempt starts: the `.part` length on a resume, 0 on a resend.
    Started { attempt: u32, offset: u64, size: Option<u64> },
    /// At today's steps (256 KiB downloads, 64 KiB uploads); within a multipart part too.
    Bytes { done: u64, size: Option<u64> },
    RetryWait { attempt: u32, retries: u32, wait: Duration, cause: Failure },
    RateLimitWait { wait: Duration },
    Paused,
    Resumed,
    Verifying,
    Finished(FileOutcome),
}

#[derive(Debug, Clone)] #[non_exhaustive]
pub struct ListedFile { pub name: String, pub size: Option<u64> }

#[derive(Debug, Clone, Copy, PartialEq, Eq)] #[non_exhaustive]
pub enum HashPurpose { SkipCheck, Resume, Verify }

#[derive(Debug, Clone, PartialEq)] #[non_exhaustive]
pub enum FileOutcome { Done { bytes: u64 }, Skipped { reason: String }, AlreadyUploaded,
                       DryRun, Failed(Failure), Stopped, Cancelled }

#[derive(Debug, Clone, PartialEq)] #[non_exhaustive]
pub enum ItemOutcome { Done, Failed(Failure), Stopped, Cancelled }
```

`Failure` is defined in item 1c and introduced here, additively, because events need it. New option fields: `DownloadOpts::events: Option<EventSink>`, `UploadOpts::events: Option<EventSink>`, `UploadOptsBuilder::events`.

Sources of the new events, all in code that exists today: `WaitingForSlot` where `acquire_on` logs "waiting for a connection slot" (`download/slots.rs:705`); `RetryWait` in `with_retries`, `parallel::Budget::after_failed_request`, the unthrottled `report_backoff` sites in `upload/retry.rs`, the single PUT's retry loop (`upload/single.rs:306`, `:447`, `:528`) and the item metadata read (`read_item_metadata` passes an empty `on_wait` to `retry_in_batch` today); `RateLimitWait` where uploads send `WaitingRateLimit` now (`report_backoff` after a 429 or 503, `upload/retry.rs:484-488`; `upload/single.rs:284`; `poll_check_limit`, `:722`); `Hashing` from a byte callback added to the hash loops in `upload/checksum.rs` and to `seed_hasher_from_part` and `compute_md5` in `download/mod.rs`; `Bytes` within a multipart part by sending the part body through the `ProgressBody` the single PUT already uses (`upload/progress_body.rs`); `ItemFinished` at the end of `download_item_with_metadata` and `upload_item`.

Speed and time left are not events. They follow from `Bytes` and time and are computed by the reducer.

**One emission path.** Each site sends an `Event`. The existing `progress` callbacks (`Fn(DownloadProgress)`, `Fn(UploadProgress)`) are fed by a private adapter from the same events, producing exactly today's sequence: new kinds that have no old counterpart map to nothing (`WaitingForSlot`), or to the old status (`RetryWait` → `Retrying`, `RateLimitWait` → `WaitingRateLimit`, the first `Hashing` of an upload → `Verifying`). The old callbacks are removed in PR 11.

**The reducer.** Pure state, no I/O, no clock of its own except through `apply`:

```rust
#[derive(Debug, Default)]
pub struct TransferState { /* private; indexed by identifier and file */ }

impl TransferState {
    pub fn new() -> Self;
    pub fn apply(&mut self, event: &Event);              // uses Instant::now()
    pub fn apply_at(&mut self, event: &Event, now: Instant);
    pub fn items(&self) -> &[ItemState];                 // in first-seen order
    pub fn item(&self, identifier: &str) -> Option<&ItemState>;
    pub fn totals(&self) -> Totals;
    pub fn failures(&self) -> &[FileFailure];            // in the order they happened
    pub fn recently_finished(&self) -> &VecDeque<Arc<str>>;
    pub fn bytes_per_sec(&self) -> f64;                  // ia-cli's ThroughputTracker, moved
}

#[derive(Debug, Clone)] #[non_exhaustive]
pub struct ItemState { pub identifier: Arc<str>, pub phase: ItemPhase, pub files: Vec<FileState>,
    pub files_total: Option<usize>, pub counts: Counts, pub bytes_done: u64,
    pub bytes_total: Option<u64>, pub started_at: Option<Instant>, pub finished_at: Option<Instant> }

#[derive(Debug, Clone)] #[non_exhaustive]
pub enum ItemPhase { Waiting, Resolving, Running, Paused, Finished(ItemOutcome) }

#[derive(Debug, Clone)] #[non_exhaustive]
pub struct FileState { pub name: Arc<str>, pub size: Option<u64>, pub phase: FilePhase,
    pub bytes_done: u64, pub attempt: u32 }

#[derive(Debug, Clone)] #[non_exhaustive]
pub enum FilePhase { Queued, WaitingForSlot, Hashing { done: u64, total: u64, purpose: HashPurpose },
    Transferring, RetryWait { until: Instant, attempt: u32, retries: u32, cause: Failure },
    RateLimitWait { until: Instant }, Paused, Verifying, Finished(FileOutcome) }

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)] #[non_exhaustive]
pub struct Counts { pub done: usize, pub skipped: usize, pub failed: usize,
                    pub stopped: usize, pub cancelled: usize }
```

Rules the reducer owns, which the six displays now each get slightly differently: bytes are counted as deltas per file; a `Started` with a lower `offset` (a resend from zero) takes the file's earlier bytes back out of the totals; a file finished twice is counted once; an item's totals come from `ItemListed`, not from counting `Verifying` events (`UploadTuiState::update` does that when no `Enumerated` came). The caller owns locking: the sink locks a `Mutex<TransferState>` and applies, as the dashboards do with their state today, and a front end reads a snapshot at its own frame rate.

**Where the reducer lives.** In `ia-core`, beside the events; reasons in section 2.

**How ia-cli adopts it.** Each display keeps its own drawing (bars, scroll position, the upload dashboard's error flash and per-minute error counts) and replaces its counting with a `TransferState`: on each event, apply it, then set the bar from `state.item(id)`. One display or one pair per pull request (PRs 6 to 9). Output is unchanged: before the old counting is deleted, each PR adds a test that replays a recorded event sequence (taken from a `wiremock` run, with retries, a skip, a failure and a resend) into the display and asserts its bar positions, lengths and messages (`indicatif::ProgressBar::position`, `length`, `message`); the test passes on the old code and must pass on the new. Showing the new states (waiting for a slot, retry countdown) in `ia-cli` is a separate, later change.

**What changes for a library user.** Nothing breaks in PRs 5 to 9. New: `progress` module, `events` fields, `IaError::code`, `Failure`. The old callbacks keep their exact sequences.

**Tests.** Event sequences for: a plain download; a resumed one (`Started { offset > 0 }`); a range download; a 429 with `Retry-After` (`RetryWait` carries the wait and attempt); a slot wait (a `ServerSlots` with a cap of 1, `with_cap` exists for tests); a multipart upload with more than one `Bytes` per part; upload hashing progress; `ItemFinished` for each outcome. A golden test per old callback asserting the adapter's sequence equals the one recorded on `main` before the change. Reducer unit tests with `apply_at`: resend from zero, duplicate finish, unknown identifier, totals and speed.

**Out of scope.** Events for metadata writes, tasks and search (`RateLimiter::pause_for`, used by the metadata and account batches, is not on a transfer path); retries inside `IaClient`'s middleware (`retry.rs:713`), which sleep where no caller can see them, other than the item metadata read above; showing the new states in `ia-cli`; a channel-based sink (a front end can forward from the callback).

### 1c. Typed failures and structured batch validation

**Proposed API.**

```rust
impl IaError {
    /// The stable code `to_json_error` puts in `error.code` (factored out of it).
    pub fn code(&self) -> &'static str;
}

/// A failure that can be cloned, compared and shown.
#[derive(Debug, Clone)] #[non_exhaustive]
pub struct Failure { /* Arc<IaError> */ }

impl Failure {
    pub fn new(error: IaError) -> Self;
    pub fn error(&self) -> &IaError;
    pub fn code(&self) -> &'static str;
    pub fn kind(&self) -> FailureKind;
    pub fn message(&self) -> String;     // the error's to_string(), as today's strings are
    pub fn is_retryable(&self) -> bool;
}
impl PartialEq for Failure { /* same code and same message */ }
impl Eq for Failure {}                   // UploadProgressStatus derives Eq
impl std::fmt::Display for Failure { /* message */ }
impl serde::Serialize for Failure { /* the message string, so a serialized UploadStatus keeps its shape */ }

/// The groups a person acts on (the front end's "needs attention" view).
#[derive(Debug, Clone, Copy, PartialEq, Eq)] #[non_exhaustive]
pub enum FailureKind { Network, ServerBusy, ServerError, NotFound, AccessDenied, SignInNeeded,
    Refused, LocalFile, DiskFull, Checksum, Stalled, Other }
```

Failures that have no `IaError` today get one, as new variants whose `Display` is today's text, added in PR 5 so `Failure::new` covers every failure: "disk full (aborted)" uses the existing `IaError::DiskFull`; new `NameCaseClash { file, kept }`, `WorkingPathTaken { file, other }` and `TaskPanicked { message }`.

Then, in one breaking pull request (PR 10), the result types only:

```rust
pub enum DownloadStatus { /* … */ Failed(Failure) }   // was Failed(String)
pub enum UploadStatus   { /* … */ Failed(Failure) }   // was Failed(String)
pub struct ItemDownloadResult { /* … */ pub files_cancelled: usize }
```

and `#[non_exhaustive]` on `DownloadStatus`, `FileDownloadResult`, `ItemDownloadResult`, `BatchDownloadResult` and `UploadResult`, with a `new` constructor on each struct. `ia-cli` builds these by literal today: `UploadResult` (tests in `commands/upload.rs`), `FileDownloadResult` (`commands/download.rs:1651`, test) and `ItemDownloadResult` (tests at `output.rs:1692`, `tui/app.rs:417`, `commands/download.rs:1663`, `:1710`). The progress-only types (`DownloadProgress`, `UploadProgress`, `UploadProgressStatus`) are not touched in PR 10, because PR 11 removes them along with the old callbacks, and with them the progress-only variants of `DownloadStatus` (`Resolving`, `Enumerated`, `Starting`, `Downloading`, `Verifying`). `ia-cli` builds `DownloadProgress` by literal outside tests (`commands/download.rs:954`) and in tests (`tui/app.rs:449`, `:465`), and `UploadProgress` in tests (`tui/upload_tab.rs:1096`, `tui/upload_app.rs:1106`); PR 11 moves those to events. Doing PRs 10 and 11 in one release means one breaking release instead of two, and every later field or variant is additive.

**Messages without flag names** (PR 12). Each message listed at the top states the fact in the library's terms ("below the minimum speed of 10240 B/s"). Advice that names a command moves to `ia-cli`, which prints it after the message, keyed by `Failure::code` or the variant, so `ia-cli`'s output stays as it is. `files::validate_filter` returns a `String` today; it returns `IaError::InvalidArgument` naming the pattern, so `ia-cli` can add the flag. The multipart messages become a new variant that carries what the advice needs:

```rust
pub enum IaError { /* … */
    /// A multipart upload failed and is kept on IA; a rerun resumes it.
    MultipartKept { identifier: String, key: String, upload_id: String,
                    parts_on_ia: u32, cause: String },
}
```

**Structured batch validation** (PR 13):

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)] #[non_exhaustive]
pub struct Problem {
    /// Numbered as a spreadsheet program numbers rows (header = 1); None without rows.
    pub row: Option<usize>,
    /// The column header as read (lowercased), e.g. "collection" or "file".
    pub column: Option<String>,
    pub identifier: String,
    pub kind: ProblemKind,
    /// One plain sentence, naming no flag.
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")] #[non_exhaustive]
pub enum ProblemKind {
    InvalidIdentifier { reason: String },
    MissingMetadata { field: String },
    FileMissing { path: PathBuf },
    NotAFile { path: PathBuf },
    RemoteNameConflict { key: String },
    RemoteNameForFolder { path: PathBuf },
    InvalidRemoteName { key: String },
    CollectionNotFound { collection: String },
    NewItemWithoutMetadata,
    ExistenceUnknown { cause: String },
}

pub struct ItemGroup { /* … */ pub rows: Vec<Option<usize>> }   // one per file, beside `files`

/// Every check before an upload, all stages at once, sorted by row then column.
/// The network checks (collections, item existence) skip items whose identifier is refused.
pub async fn check_batch(client: &IaClient, groups: &[ItemGroup], base: &UploadOpts) -> Vec<Problem>;
/// The checks that send no request.
pub fn check_batch_offline(groups: &[ItemGroup], base: &UploadOpts) -> Vec<Problem>;

pub enum IaError { /* … */ BatchRefused { problems: Vec<Problem> } }
```

`validate_batch`, `validate_groups` and `check_keys` keep their signatures, are built on `check_batch`, and return `IaError::BatchRefused`, whose `Display` keeps today's "batch validation failed:" layout and whose `to_json_error` adds a `problems` array. A user who matched `IaError::Config` for these refusals must match `BatchRefused`; this is part of the breaking release.

**How ia-cli adopts it.** PR 10: match arms take `Failure`; the job log writes `failure.message()`; `--json` output is unchanged because the hand-built failure object (`commands/upload.rs:1874-1884`) takes `failure.message()` where it took the string, and `write_item_joblog` reads `files_cancelled`. PR 12: hints added in `ia-cli` where the message used to name a flag; existing message tests move to `ia-cli`. PR 13: the dry run and the upload print every problem at once instead of the first stage's (a visible improvement, in the release notes), and `--json` carries `problems` with rows and columns.

**What changes for a library user, and how to migrate.**

- `Failed(msg)` patterns become `Failed(f)`; `msg` becomes `f.message()` or `f.to_string()`.
- A `match` on any of the five newly `#[non_exhaustive]` types needs a wildcard arm; struct literals become `Type::new(…)`.
- The `progress` callback arguments and `pause_flag` are gone (PR 11): set `opts.events` and `opts.control` instead. `DownloadStatus` keeps only outcomes; progress comes from `Event`.
- Batch refusals: `IaError::Config(text)` becomes `IaError::BatchRefused { problems }`; the text is `to_string()` as before.
- Multipart failures that keep the upload: `IaError::UploadFailed` becomes `IaError::MultipartKept`.

**Tests.** `Failure` equality, `Display` and `Serialize`; `ia-cli upload --json` and `download --json` output for a failed file is byte-for-byte as on `main`; `IaError::code` agrees with `to_json_error` for every variant (one table test); `FailureKind` for each variant group. `check_batch` on a spreadsheet with problems in several stages returns all of them with rows and columns; a refused identifier sends no request (mock request count); order by row. `ia-cli` output tests for each moved hint.

**Out of scope.** Problems found while reading the spreadsheet (a header given twice, a row with a blank identifier, which is skipped without a word today); keeping the spreadsheet's row order in `ItemGroup` (groups are ordered by identifier, `BTreeMap` in `group_rows`); a code in job log lines. These belong to the upload leftovers in section 3.

## 2. Where the app layer should live

Recommendation: **the reducer goes in `ia-core`; jobs, the job store and app settings go in a new crate in this workspace**, between `ia-core` and the two front ends, created when the job store work starts and not before.

Reasons for the reducer in `ia-core`:

- It is the meaning of the events. Every change to an event changes the reducer, and in one crate both change in one pull request with private fields shared.
- It is pure: no I/O, no new dependency, no policy. Any library user building a display wants it, not only an app.
- All six `ia-cli` displays use it. In a separate crate, `ia-cli` would depend on the app crate just to draw a progress bar.

Reasons for a separate crate for jobs and settings:

- They are policy, not transport: the workspace folder layout, `job.toml` and `state.toml`, the rule that a new job is a draft until a person starts it, the defaults a person picks in Settings. A script that only uploads should not inherit them.
- `ia-core` already has 28 public modules. Keeping the job store out keeps its public surface about transfers and archive.org.
- Both front ends need the same job behaviour; one crate in this workspace keeps `ia-cli job …` and the desktop app on one implementation, released with the same tag.

What stays in `ia-core` regardless: the job log (`joblog.rs`; resume depends on it), the batch runners (upload's is already there; download's moves there, section 3), `IaConfig` and `ia.ini`. The cost of the new crate is one more `Cargo.toml` and a second git dependency for the desktop app, both from the same repository and tag. Its name is open question 7.

## 3. The later items

**Batch download runner in the library.** Moves the batch logic of `ia-cli download` into `ia-core`: the identifier source (list, file, search stream), resume from the job log, several destinations with disk-full failover (`disk_pool.rs` is already in `ia-core`), the job log writes (`write_item_joblog`), the decision to set `one_file_run`, and one code path for the dashboard and plain output. It needs 1a (cancel and pause per item through `Control::child`), 1b (`ItemFinished` and the reducer replace the per-item bookkeeping in `run`, `download_batch_with_pool` and `download_batch_items`) and 1c (typed item failures in its results). Large: three or four pull requests; most of `commands/download.rs` (1,966 lines) moves or goes.

**Job record and job store.** The job log gains a start record and an end record carrying a job ID, the source, the options and the totals. An older `ia-cli` must not count them: `joblog::read` skips only lines that do not parse (`joblog.rs:192-196`), and `JoblogEntry` accepts unknown fields, so a record carrying `ts`, `op`, `item`, `file` and `status` would be read as an ordinary entry. The records therefore use an `op` that no existing reader filters on, and every reader in `joblog.rs` is checked against them in that step. The job store (job folder, `job.toml`, `state.toml`, workspace listing, a lock per job) is new and goes in the app crate, with `ia-cli job new|list|check|show|start|pause` as its first user. It needs the download runner, 1c's `Problem` list for `job check`, and 1b's reducer for the counts in `state.toml`. Medium.

**Upload leftovers.** What `ia-cli upload` still does itself: building the resume set from the job log, column checks, and the dry-run plan, which should be data (items, files, sizes, keys, new or existing item) rather than printed text. Also the spreadsheet reading problems left out of 1c, returned as `Problem`s, and keeping row order. It needs 1c. Small: one or two pull requests.

**Metadata batch runner.** Bulk metadata import and modify from `commands/metadata.rs`, with the patch for each item returned as data before it is sent, so a person can review the diff and the same patch is then sent. It needs 1a (cancel between items), 1b (new `EventKind` variants for metadata, additive because the enum is `#[non_exhaustive]`) and 1c (typed failures). Medium. Metadata export is larger and can wait.

## 4. Order of pull requests

Each pull request changes `ia-core` and moves `ia-cli` onto the change. Each passes `cargo test -p ia-core -p ia-cli` and `cargo clippy -p ia-core -p ia-cli -- -D warnings`, with hermetic tests only. Unless listed as a visible change, `ia-cli`'s output and behaviour stay as they are, shown by its existing tests plus the replay tests in 1b. User-visible changes update `docs/usage.md`, help text and the release notes. No release is cut in the middle of a phase.

| PR | Change | ia-cli in the same PR | Visible change |
|---|---|---|---|
| 1 | `control` module; download cancel (single stream, ranges, slot and retry waits, `JoinSet`); `IaError::Cancelled` | download Ctrl-C cancels, waits briefly, exits 130 | `.part.json` is recorded on Ctrl-C |
| 2 | download pause | download dashboard `p`, `q` cancels | new key |
| 3 | upload cancel; hashing and the key-lock wait cancellable; `UploadStatus::Cancelled` | upload dashboard `q` cancels; plain upload Ctrl-C | Ctrl-C prints a summary |
| 4 | upload pause through `UploadOpts::control`; `upload_batch` pauses | upload dashboard `p` uses `control` | none |
| | **Release: minor, additive only** | | |
| 5 | `progress` module types, `Failure`, `IaError::code`, `IaError` variants for the failures that have none; download emission; old download callback fed by the adapter | every download display runs through the adapter | none |
| 6 | `TransferState` for download events | `DownloadDisplay`, `BatchDisplay` on it | none |
| 7 | `ThroughputTracker` moves into `TransferState` | download dashboard `TuiState` on it | none |
| 8 | upload emission: bytes within a part, hashing, waits with length and attempt, item finished; old upload callback fed by the adapter; `TransferState` handles uploads | `UploadDisplay`, `UploadBatchDisplay` on it | none |
| 9 | none | upload dashboard `UploadTuiState` on it | none |
| | **Release: minor, additive only** | | |
| 10 | `Failed(Failure)` in `DownloadStatus` and `UploadStatus`; `#[non_exhaustive]` and `new` on five result types; `files_cancelled` | match arms, job log, tests | none (`--json` unchanged) |
| 11 | `progress` arguments removed from `download_item`, `download_item_with_metadata`, `download_file`, `upload_item`, `upload_group`, `upload_groups`, `upload_batch`, `upload_file`, `upload_file_multipart`, and `pause_flag` from `upload_item` and `upload_group`; `DownloadProgress`, `UploadProgress`, `UploadProgressStatus`, `ProgressCallback` and the progress-only `DownloadStatus` variants removed | all callers use `events` and `control` | none |
| 12 | messages without flag names; `IaError::MultipartKept`; `validate_filter` returns `IaError` | hints printed by `ia-cli` | none |
| 13 | `Problem`, `check_batch`, `ItemGroup::rows`, `IaError::BatchRefused` | dry run and upload print all problems; `--json` gains `problems` | all problems at once |
| | **Release: minor, breaking, with migration notes** | | |

PR 5 is the largest. It has no new `ia-cli` code, but every `ia-cli` download display is then fed through the new emission path, so `ia-cli`'s tests check the adapter; the golden sequence tests check it exactly.

## 5. Open questions

1. Should `ia-core` name `tokio-util` as a direct dependency for `CancellationToken`, which is already compiled in through `reqwest` and `h2`? Recommendation: yes, wrapped in `Control` so it stays out of public signatures.
2. Should a paused download drop its connection and ask with `Range` on resume, or hold the connection open? Recommendation: drop it; a held connection keeps a server slot and meets the stall detector and server timeouts.
3. Should pausing a single-PUT upload let the file in flight finish, or stop it and send it again from the start on resume? Recommendation: let it finish, and have the front end say "pausing after the current file".
4. Should plain `ia-cli upload` handle Ctrl-C as `ia-cli download` does (cancel cleanly, print the summary, exit 130), which is a visible change? Recommendation: yes, in PR 3.
5. Should the old progress callbacks be removed in the breaking release (PR 11), or kept deprecated for one more release? Recommendation: remove them in PR 11; the adapter is code nobody else needs once `ia-cli` has moved.
6. A failed file in `ia-cli upload --json` always has `error.code` `"upload_failed"`; should it also carry the failure's own code (`rate_limited`, `checksum_mismatch`, …)? Recommendation: yes, as an additive `cause` key after PR 10, keeping `code` and `message` as they are.
7. What is the new crate called, and when is it created? Recommendation: `ia-app`, created in the first pull request of the job store and not earlier.
8. Review bugs 6 (dropping `download_item` does not stop it) and 31 (quitting the upload dashboard does not stop uploads) are fixed by PRs 1 and 3 as written: close those issues from these pull requests, or fix them separately first? Recommendation: close them from PRs 1 and 3.
9. Should finished items in `TransferState` keep a row per file, which costs memory in batches of hundreds of thousands of files? Recommendation: keep counts and failures, drop file rows once an item finishes, and revisit when the job store needs them.
10. Is the three-release split (after PR 4, PR 9, PR 13) right, or should the additive phases be released together? Recommendation: three releases, so each phase is in use before the breaking one.
