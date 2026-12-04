//! Bandwidth test against the IA-S3 speed-test endpoint
//! (`https://s3.us.archive.org/?bw`).
//!
//! The endpoint serves a browser page whose script defines the protocol:
//! a download test is `PUT /?bwtest=down&bytes=N` with an empty body, answered
//! with N bytes; an upload test is `PUT /?bwtest=up` with an N-byte body,
//! answered with JSON `{"bytes": N, "time": seconds}`. This module runs the
//! page's automatic test from the command line: per direction, a ramp of
//! requests on one connection at a time that grows until it fills about 15
//! seconds, reporting the rate of the largest completed request.
//!
//! IA operations agreed to the test with one hard limit: 1 GB or less of
//! total upload or download per call. `MAX_BYTES_PER_RUN` enforces it as a
//! fixed rule: every request takes its size from a `Budget` before it is
//! sent, retries draw again, and nothing outside this module can reach the
//! constant. Design: `docs/plans/2026-11-30-bandwidth-test.md`.
//!
//! The numbered "open question" comments refer to the questions for IA
//! operations in that plan; each marks a place where the code takes the
//! strict reading until the question is answered.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{CONTENT_LENGTH, LOCATION};
use reqwest::StatusCode;
use tokio::time::Instant;

use crate::client::IaClient;
use crate::error::{IaError, Result};
use crate::retry::{backoff_policy, wait_before_retry, STANDARD_MAX_DELAY, STANDARD_MIN_DELAY};

/// The most bytes one speed test moves, download and upload together,
/// counted as requested sizes with failed and cut-off requests included.
/// The limit agreed with IA operations for this test.
///
/// Open question 1 (per request, per direction, or per run): this is the
/// strict reading, one budget for the whole run, split evenly between the
/// directions that run ([`share_for`]). Widening it to 1 GB per direction
/// changes only `share_for`.
const MAX_BYTES_PER_RUN: u64 = 1_000_000_000;

/// The size of the first request in each direction, as in the page.
const FIRST_REQUEST: u64 = 250_000;

/// No request starts when less than this is left of a direction's budget,
/// so the tail of the budget never becomes a request of a few bytes.
const MIN_REQUEST: u64 = 250_000;

/// Each request is at most this many times the previous one, as in the page.
const GROWTH: u64 = 8;

/// The share of the time left that the next request is sized to fill, as in
/// the page.
const FILL: f64 = 0.8;

/// Attempts at one request size before the direction fails: the first and
/// two retries.
const ATTEMPTS: u32 = 3;

/// A `Retry-After` longer than this ends the direction instead of being
/// waited out. This is an exception to the rule that every retry honours
/// `Retry-After` in full (`retry::wait_before_retry`): a speed test that
/// waits minutes measures nothing the user asked for, and the error tells
/// the user when to try again.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// The upload body is this block, repeated.
const BLOCK_LEN: usize = 1_000_000;

/// How often the progress callback is called while a request runs.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// A request still running after this much transfer time in its direction
/// is cut off. Fixed; public so a caller can name it in its output.
pub const DEADLINE: Duration = Duration::from_secs(30);

/// The time rules of one direction. Fixed for users ([`Limits::FIXED`]);
/// the tests shrink them so a stall test takes seconds. The byte cap is not
/// part of this struct and cannot be changed.
#[derive(Clone, Copy, Debug)]
struct Limits {
    /// The ramp sizes requests to fill this much transfer time.
    target: Duration,
    /// No request starts after this much transfer time (the page's loop
    /// condition `15 − elapsed > 1`).
    last_start: Duration,
    /// A request still running at this much transfer time is cut off.
    deadline: Duration,
    /// The whole direction, retry waits included, ends at this wall time.
    wall_cap: Duration,
}

impl Limits {
    const FIXED: Limits = Limits {
        target: Duration::from_secs(15),
        last_start: Duration::from_secs(14),
        deadline: DEADLINE,
        wall_cap: Duration::from_secs(120),
    };
}

/// A direction of the test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Direction {
    Download,
    Upload,
}

impl Direction {
    /// `"download"` or `"upload"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Download => "download",
            Direction::Upload => "upload",
        }
    }
}

impl std::fmt::Display for Direction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which directions to test. [`Default`] is both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpeedtestOpts {
    pub download: bool,
    pub upload: bool,
}

impl Default for SpeedtestOpts {
    fn default() -> Self {
        Self::both()
    }
}

impl SpeedtestOpts {
    /// Download, then upload.
    pub fn both() -> Self {
        Self {
            download: true,
            upload: true,
        }
    }

    /// One direction only.
    pub fn only(direction: Direction) -> Self {
        Self {
            download: direction == Direction::Download,
            upload: direction == Direction::Upload,
        }
    }
}

/// How one request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// It moved every byte it asked for.
    Ok,
    /// An error answer, a transport error, or a body of the wrong length.
    Failed,
    /// Still running at the direction's deadline, and stopped there.
    CutOff,
}

impl Outcome {
    /// `"ok"`, `"failed"` or `"cut_off"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Failed => "failed",
            Outcome::CutOff => "cut_off",
        }
    }
}

/// One request of the test.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RequestSample {
    /// The size taken from the budget for this request.
    pub requested: u64,
    /// The bytes that moved: received for a download; for an upload, the
    /// body size once the server answered, what was handed to the
    /// connection for a failed one, and 0 for one cut off (its arrival
    /// cannot be known).
    pub bytes: u64,
    /// Download: from the response headers to the last byte. Upload: from
    /// just before sending to the server's answer. Client clock.
    pub seconds: f64,
    pub outcome: Outcome,
    /// Upload only: the server's own count of the body.
    pub server_bytes: Option<u64>,
    /// Upload only: the server's own time for the body, in seconds.
    pub server_seconds: Option<f64>,
}

impl RequestSample {
    fn new(requested: u64, bytes: u64, seconds: f64, outcome: Outcome) -> Self {
        Self {
            requested,
            bytes,
            seconds,
            outcome,
            server_bytes: None,
            server_seconds: None,
        }
    }
}

/// What the progress callback of [`speedtest`] is given while a direction
/// runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpeedtestProgress {
    pub direction: Direction,
    /// Bytes moved so far in this direction.
    pub bytes: u64,
    /// Bytes requested so far in this direction: the sizes of the requests
    /// sent, the one in flight included. Never less than `bytes`, and it
    /// grows by a whole request at a time, so it is the length of a progress
    /// bar that `bytes` fills.
    pub requested: u64,
}

/// The result of a direction: the request it is taken from.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Rate {
    pub bytes_per_second: f64,
    pub bytes: u64,
    pub seconds: f64,
    /// True when no request completed and the rate is that of a request
    /// cut off at the deadline: a valid rate, but a weaker one.
    pub cut_off: bool,
    /// Upload only: the server's count and time for this request.
    pub server_bytes: Option<u64>,
    pub server_seconds: Option<f64>,
}

/// One direction of a run.
#[derive(Debug)]
#[non_exhaustive]
pub struct DirectionReport {
    pub direction: Direction,
    /// `None` when the direction failed (see `error`).
    pub rate: Option<Rate>,
    /// Bytes taken from the budget, failed and cut-off requests included.
    pub total_bytes: u64,
    pub requests: Vec<RequestSample>,
    pub error: Option<IaError>,
}

/// The result of a run.
#[derive(Debug)]
#[non_exhaustive]
pub struct SpeedtestReport {
    /// The S3 host tested.
    pub host: String,
    /// Connections used at once: always 1.
    pub connections: usize,
    /// The cancel future resolved before the run finished.
    pub interrupted: bool,
    /// Bytes taken from the budget in both directions.
    pub total_bytes: u64,
    /// `None` when not asked for, or not reached before an interruption.
    pub download: Option<DirectionReport>,
    pub upload: Option<DirectionReport>,
}

impl SpeedtestReport {
    /// True when the run was not interrupted and every direction it ran
    /// produced a rate.
    pub fn succeeded(&self) -> bool {
        !self.interrupted
            && [&self.download, &self.upload]
                .into_iter()
                .flatten()
                .all(|d| d.rate.is_some())
    }
}

/// Measure download and/or upload speed against the IA-S3 bandwidth test
/// endpoint of the client's host (`s3.us.archive.org` for `archive.org`).
///
/// Download runs first. Each direction takes about 15 seconds, and the run
/// moves at most 1 GB in all; neither can be changed. `progress` is called
/// with the bytes moved and requested so far in a direction while it runs. When `cancel`
/// resolves, the request in flight is dropped, nothing more is sent, and
/// the report built so far is returned with `interrupted` set.
///
/// `Err` only when the run cannot start: both directions off, or a client
/// that cannot be built. A direction that ran and failed carries its error
/// in its [`DirectionReport`].
pub async fn speedtest<P, C>(
    client: &IaClient,
    opts: SpeedtestOpts,
    progress: P,
    cancel: C,
) -> Result<SpeedtestReport>
where
    P: Fn(SpeedtestProgress) + Send + Sync,
    C: Future<Output = ()> + Send,
{
    run(client, opts, &progress, cancel, Limits::FIXED).await
}

type Progress<'a> = &'a (dyn Fn(SpeedtestProgress) + Send + Sync);

async fn run<C: Future<Output = ()> + Send>(
    client: &IaClient,
    opts: SpeedtestOpts,
    progress: Progress<'_>,
    cancel: C,
    limits: Limits,
) -> Result<SpeedtestReport> {
    let mut directions = Vec::new();
    if opts.download {
        directions.push(Direction::Download);
    }
    if opts.upload {
        directions.push(Direction::Upload);
    }
    if directions.is_empty() {
        return Err(IaError::InvalidArgument(
            "a speed test needs at least one direction".into(),
        ));
    }

    let host = s3_host(client);
    let target = Target {
        // Open question 3 (credentials): the transport carries the
        // User-Agent only, never an Authorization header, as the page does.
        http: client.speedtest_http()?,
        base: format!("{}://{}/", client.protocol(), host),
        block: random_block(),
    };
    let share = share_for(directions.len() as u64);
    let mut cancel = std::pin::pin!(cancel);

    let mut report = SpeedtestReport {
        host,
        // Open question 6 (connections per client): one at a time, as the
        // page does.
        connections: 1,
        interrupted: false,
        total_bytes: 0,
        download: None,
        upload: None,
    };
    for direction in directions {
        let mut budget = Budget::new(share);
        let (dir, interrupted) = run_direction(
            &target,
            direction,
            &mut budget,
            progress,
            &mut cancel,
            limits,
        )
        .await;
        report.total_bytes += dir.total_bytes;
        if interrupted && dir.requests.is_empty() {
            report.interrupted = true;
            break;
        }
        match direction {
            Direction::Download => report.download = Some(dir),
            Direction::Upload => report.upload = Some(dir),
        }
        if interrupted {
            report.interrupted = true;
            break;
        }
    }
    Ok(report)
}

/// The host the test is sent to: `archive.org` maps to its S3 host, as for
/// uploads (`upload::build_s3_url`); any other host is used as given.
///
/// Open question 9 (hosts other than archive.org): allowed, so the tests
/// and a staging host can be used; `-H` with a host that is not an S3
/// bandwidth test endpoint fails with an error from that host's answers.
fn s3_host(client: &IaClient) -> String {
    match client.host() {
        "archive.org" => "s3.us.archive.org".to_string(),
        other => other.to_string(),
    }
}

/// Each direction's budget when `directions` directions run.
fn share_for(directions: u64) -> u64 {
    MAX_BYTES_PER_RUN / directions.max(1)
}

/// The bytes a direction may still move. Every request takes its size from
/// here before it is sent, and nothing is ever given back.
struct Budget {
    remaining: u64,
}

impl Budget {
    fn new(total: u64) -> Self {
        Self { remaining: total }
    }

    /// Take `want` bytes, or what is left if that is less. `None` when less
    /// than [`MIN_REQUEST`] is left: the direction stops.
    fn take(&mut self, want: u64) -> Option<u64> {
        if self.remaining < MIN_REQUEST || want == 0 {
            return None;
        }
        let n = want.min(self.remaining);
        self.remaining -= n;
        Some(n)
    }
}

/// The size of the next request, before the budget clamps it: the page's
/// `min(n × 8, rate × (15 s − elapsed) × 0.8)`, at least one byte. `rate` is
/// that of the last completed request, in bytes per second; `elapsed` is
/// the transfer time so far.
fn next_size(last: u64, rate: f64, elapsed: Duration, target: Duration) -> u64 {
    let grown = last.saturating_mul(GROWTH) as f64;
    let left = target.as_secs_f64() - elapsed.as_secs_f64();
    let by_time = rate * left * FILL;
    let next = if by_time.is_nan() {
        grown
    } else {
        grown.min(by_time)
    };
    // `as` saturates a float that is out of range.
    next.round().max(1.0) as u64
}

/// The direction's result: the completed request that moved the most bytes
/// (the later one on a tie, as the page does); a cut-off request only when
/// none completed.
fn best_rate(samples: &[RequestSample]) -> Option<Rate> {
    let pick = |outcome: Outcome| {
        samples
            .iter()
            .filter(|s| s.outcome == outcome && s.bytes > 0)
            .fold(None::<&RequestSample>, |best, s| match best {
                Some(b) if b.bytes > s.bytes => Some(b),
                _ => Some(s),
            })
    };
    let (sample, cut_off) = match pick(Outcome::Ok) {
        Some(s) => (s, false),
        None => (pick(Outcome::CutOff)?, true),
    };
    Some(Rate {
        bytes_per_second: rate_of(sample.bytes, sample.seconds),
        bytes: sample.bytes,
        seconds: sample.seconds,
        cut_off,
        server_bytes: sample.server_bytes,
        server_seconds: sample.server_seconds,
    })
}

/// Bytes per second; infinite for a request that took no measurable time.
fn rate_of(bytes: u64, seconds: f64) -> f64 {
    if seconds > 0.0 {
        bytes as f64 / seconds
    } else {
        f64::INFINITY
    }
}

/// A 1,000,000-byte block of pseudo-random bytes (splitmix64), repeated to
/// make an upload body. It only needs to be incompressible in case anything
/// on the path compresses; it does not need to be secure.
fn random_block() -> Bytes {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut block = Vec::with_capacity(BLOCK_LEN);
    while block.len() < BLOCK_LEN {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let take = (BLOCK_LEN - block.len()).min(8);
        block.extend_from_slice(&z.to_le_bytes()[..take]);
    }
    Bytes::from(block)
}

/// What every request of a run shares.
struct Target {
    http: reqwest::Client,
    /// `{protocol}://{host}/`
    base: String,
    block: Bytes,
}

/// What a request in flight has done so far, readable when it is cut off.
#[derive(Default)]
struct Probe {
    moved: Arc<AtomicU64>,
    /// When the measured interval started (see [`RequestSample::seconds`]).
    started: Mutex<Option<Instant>>,
}

impl Probe {
    fn start(&self) {
        if let Ok(mut s) = self.started.lock() {
            *s = Some(Instant::now());
        }
    }

    fn moved(&self) -> u64 {
        self.moved.load(Ordering::Relaxed)
    }

    fn seconds(&self) -> f64 {
        self.started
            .lock()
            .ok()
            .and_then(|s| *s)
            .map_or(0.0, |s| s.elapsed().as_secs_f64())
    }
}

/// A request that completed.
struct Done {
    bytes: u64,
    seconds: f64,
    server_bytes: Option<u64>,
    server_seconds: Option<f64>,
}

/// A request that failed.
struct Fail {
    error: Box<IaError>,
    retryable: bool,
    retry_after: Option<Duration>,
}

impl Fail {
    fn retry(error: IaError) -> Self {
        Self {
            error: Box::new(error),
            retryable: true,
            retry_after: None,
        }
    }

    fn fatal(error: IaError) -> Self {
        Self {
            error: Box::new(error),
            retryable: false,
            retry_after: None,
        }
    }
}

fn failed(direction: Direction, message: String) -> IaError {
    IaError::SpeedtestFailed {
        direction: direction.as_str().to_string(),
        message,
    }
}

/// Run one direction. Returns its report, and whether `cancel` resolved.
async fn run_direction<C: Future<Output = ()>>(
    target: &Target,
    direction: Direction,
    budget: &mut Budget,
    progress: Progress<'_>,
    cancel: &mut Pin<&mut C>,
    limits: Limits,
) -> (DirectionReport, bool) {
    let mut rep = DirectionReport {
        direction,
        rate: None,
        total_bytes: 0,
        requests: Vec::new(),
        error: None,
    };
    let wall_start = Instant::now();
    let policy = backoff_policy(STANDARD_MIN_DELAY, STANDARD_MAX_DELAY, ATTEMPTS - 1);
    let mut transfer = Duration::ZERO;
    let mut moved_before = 0u64;
    let mut want = FIRST_REQUEST;
    let mut failures = 0u32;
    // Why the loop ended without a result, if it did, for the error.
    let mut last_error: Option<IaError> = None;
    let mut wall_capped = false;
    // An upload cut off before the server answered: what it had handed to
    // the connection by then.
    let mut upload_handed: Option<u64> = None;

    loop {
        if transfer >= limits.last_start {
            break;
        }
        if wall_start.elapsed() >= limits.wall_cap {
            wall_capped = true;
            break;
        }
        // A cancel that is already pending stops the direction before
        // anything more is taken from the budget or sent.
        if futures::FutureExt::now_or_never(cancel.as_mut()).is_some() {
            return (finish(rep), true);
        }
        let Some(n) = budget.take(want) else { break };
        rep.total_bytes += n;

        let to_deadline = limits.deadline.saturating_sub(transfer);
        let to_wall_cap = limits.wall_cap.saturating_sub(wall_start.elapsed());
        let time_left = to_deadline.min(to_wall_cap);
        let cut_at = Instant::now() + time_left;
        let started = Instant::now();
        let probe = Probe::default();
        let request = one_request(target, direction, n, &probe);
        tokio::pin!(request);
        let mut tick = tokio::time::interval(PROGRESS_INTERVAL);
        let result = loop {
            tokio::select! {
                biased;
                () = &mut *cancel => {
                    // The request in flight is dropped; record what it did.
                    let bytes = cut_off_bytes(direction, &probe, n);
                    report_progress(progress, direction, moved_before + bytes, rep.total_bytes);
                    rep.requests.push(RequestSample::new(
                        n,
                        bytes,
                        probe.seconds(),
                        Outcome::CutOff,
                    ));
                    return (finish(rep), true);
                }
                r = &mut request => break Some(r),
                () = tokio::time::sleep_until(cut_at) => break None,
                _ = tick.tick() => report_progress(
                    progress,
                    direction,
                    moved_before + probe.moved(),
                    rep.total_bytes,
                ),
            }
        };
        transfer += started.elapsed();

        match result {
            None => {
                // Cut off at the deadline. For a download, what moved is a
                // valid rate; an upload's arrival cannot be known without
                // the server's answer (see `cut_off_bytes`).
                wall_capped = to_wall_cap < to_deadline;
                if direction == Direction::Upload {
                    upload_handed = Some(probe.moved().min(n));
                }
                let bytes = cut_off_bytes(direction, &probe, n);
                moved_before += bytes;
                report_progress(progress, direction, moved_before, rep.total_bytes);
                rep.requests.push(RequestSample::new(
                    n,
                    bytes,
                    probe.seconds(),
                    Outcome::CutOff,
                ));
                break;
            }
            Some(Ok(done)) => {
                moved_before += done.bytes;
                report_progress(progress, direction, moved_before, rep.total_bytes);
                let mut sample = RequestSample::new(n, done.bytes, done.seconds, Outcome::Ok);
                sample.server_bytes = done.server_bytes;
                sample.server_seconds = done.server_seconds;
                rep.requests.push(sample);
                failures = 0;
                want = next_size(
                    n,
                    rate_of(done.bytes, done.seconds),
                    transfer,
                    limits.target,
                );
            }
            Some(Err(fail)) => {
                let bytes = probe.moved().min(n);
                moved_before += bytes;
                report_progress(progress, direction, moved_before, rep.total_bytes);
                rep.requests.push(RequestSample::new(
                    n,
                    bytes,
                    probe.seconds(),
                    Outcome::Failed,
                ));
                failures += 1;
                last_error = Some(failed(
                    direction,
                    format!("the last request failed: {}", fail.error),
                ));
                if !fail.retryable || failures >= ATTEMPTS {
                    rep.error = Some(*fail.error);
                    break;
                }
                if let Some(wait) = fail.retry_after.filter(|w| *w > MAX_RETRY_AFTER) {
                    rep.error = Some(failed(
                        direction,
                        format!(
                            "the server asked to wait {} s before trying again ({}); try again later",
                            wait.as_secs(),
                            fail.error
                        ),
                    ));
                    break;
                }
                let wait = wait_before_retry(fail.retry_after, &policy, failures - 1);
                if wall_start.elapsed() + wait >= limits.wall_cap {
                    rep.error = Some(failed(
                        direction,
                        format!(
                            "gave up after {} s without a result ({})",
                            limits.wall_cap.as_secs(),
                            fail.error
                        ),
                    ));
                    break;
                }
                tokio::select! {
                    biased;
                    () = &mut *cancel => return (finish(rep), true),
                    () = tokio::time::sleep(wait) => {}
                }
                // Open question 4 (whether the upload test stores
                // anything): resending an upload to the service root is
                // taken to be harmless, as no item is named.
                want = n;
            }
        }
    }

    if rep.error.is_none() && best_rate(&rep.requests).is_none() {
        rep.error = Some(if let Some(e) = last_error.filter(|_| failures > 0) {
            // The budget or the time ran out while retrying a failure.
            e
        } else if let Some(handed) = upload_handed.filter(|h| *h > 0) {
            // Data was going out, but no upload finished, and only the
            // server's answer says how much arrived.
            let limit = if wall_capped {
                limits.wall_cap
            } else {
                limits.deadline
            };
            failed(
                direction,
                format!(
                    "no upload finished within {} s ({handed} bytes were handed to the \
                     connection, but only the server's answer shows how much arrived): the \
                     uplink is too slow to measure, or the server stopped reading",
                    limit.as_secs()
                ),
            )
        } else if wall_capped {
            failed(
                direction,
                format!("no result within {} s", limits.wall_cap.as_secs()),
            )
        } else {
            failed(
                direction,
                format!("no data moved in {} s", limits.deadline.as_secs()),
            )
        });
    }
    (finish(rep), false)
}

fn report_progress(progress: Progress<'_>, direction: Direction, bytes: u64, requested: u64) {
    progress(SpeedtestProgress {
        direction,
        bytes,
        requested,
    });
}

/// The bytes a request cut off before it finished counts as moved. A
/// download counts what it received. An upload counts nothing: the client
/// only knows what it handed to the connection, which can sit in a send
/// buffer the server never reads, and only the server's answer says what
/// arrived. So a cut-off upload never yields a rate.
fn cut_off_bytes(direction: Direction, probe: &Probe, n: u64) -> u64 {
    match direction {
        Direction::Download => probe.moved().min(n),
        Direction::Upload => 0,
    }
}

/// Set the direction's rate from its requests, unless it failed.
fn finish(mut rep: DirectionReport) -> DirectionReport {
    rep.rate = if rep.error.is_none() {
        best_rate(&rep.requests)
    } else {
        None
    };
    rep
}

async fn one_request(
    target: &Target,
    direction: Direction,
    n: u64,
    probe: &Probe,
) -> std::result::Result<Done, Fail> {
    match direction {
        Direction::Download => download(target, n, probe).await,
        Direction::Upload => upload(target, n, probe).await,
    }
}

/// Classify a response status: success passes; 429 and 5xx are retried
/// (with the server's `Retry-After`); a redirect is not followed; any other
/// status ends the direction.
fn check_status(direction: Direction, resp: &reqwest::Response) -> std::result::Result<(), Fail> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let retry_after = crate::retry::extract_retry_after(resp.headers());
    if status.is_redirection() {
        let location = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("no Location header");
        return Err(Fail::fatal(failed(
            direction,
            format!(
                "the server redirected the test to {location} (HTTP {}); the test does not follow redirects",
                status.as_u16()
            ),
        )));
    }
    let error = IaError::Http {
        status: status.as_u16(),
        message: status.canonical_reason().unwrap_or("error").to_string(),
        retry_after,
    };
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        Err(Fail {
            error: Box::new(error),
            retryable: true,
            retry_after: retry_after.map(Duration::from_secs),
        })
    } else {
        Err(Fail::fatal(error))
    }
}

fn transport(e: reqwest::Error) -> Fail {
    Fail::retry(IaError::Network(e.into()))
}

/// `PUT ?bwtest=down&bytes=n`, empty body. Reads at most `n` bytes: a body
/// longer or shorter than asked fails the request.
async fn download(target: &Target, n: u64, probe: &Probe) -> std::result::Result<Done, Fail> {
    let d = Direction::Download;
    let url = format!("{}?bwtest=down&bytes={n}", target.base);
    let mut resp = target
        .http
        .put(&url)
        .header(CONTENT_LENGTH, 0)
        .send()
        .await
        .map_err(transport)?;
    check_status(d, &resp)?;
    probe.start();
    if let Some(len) = resp.content_length() {
        if len != n {
            return Err(Fail::retry(failed(
                d,
                format!("the server announced {len} bytes for a request of {n}"),
            )));
        }
    }
    let mut got = 0u64;
    while let Some(chunk) = resp.chunk().await.map_err(transport)? {
        let len = chunk.len() as u64;
        if got + len > n {
            // Count no byte past the request, and read no further.
            probe.moved.fetch_add(n - got, Ordering::Relaxed);
            return Err(Fail::retry(failed(
                d,
                format!("the server sent more than the {n} bytes asked for"),
            )));
        }
        got += len;
        probe.moved.fetch_add(len, Ordering::Relaxed);
    }
    if got < n {
        return Err(Fail::retry(failed(
            d,
            format!("the answer ended after {got} of {n} bytes"),
        )));
    }
    Ok(Done {
        bytes: n,
        seconds: probe.seconds(),
        server_bytes: None,
        server_seconds: None,
    })
}

/// The upload test's answer.
#[derive(serde::Deserialize)]
struct Ack {
    bytes: u64,
    time: f64,
}

/// `PUT ?bwtest=up` with an `n`-byte body and an explicit `Content-Length`
/// (IA-S3 does not accept chunked bodies).
async fn upload(target: &Target, n: u64, probe: &Probe) -> std::result::Result<Done, Fail> {
    let d = Direction::Upload;
    let url = format!("{}?bwtest=up", target.base);
    let block = target.block.clone();
    let moved = probe.moved.clone();
    let body = futures::stream::unfold(n, move |left| {
        let block = block.clone();
        let moved = moved.clone();
        async move {
            if left == 0 {
                return None;
            }
            let len = (block.len() as u64).min(left);
            moved.fetch_add(len, Ordering::Relaxed);
            Some((
                Ok::<Bytes, std::io::Error>(block.slice(..len as usize)),
                left - len,
            ))
        }
    });
    probe.start();
    let resp = target
        .http
        .put(&url)
        .header(CONTENT_LENGTH, n)
        .body(reqwest::Body::wrap_stream(body))
        .send()
        .await
        .map_err(transport)?;
    check_status(d, &resp)?;
    let answer = resp.bytes().await.map_err(transport)?;
    let seconds = probe.seconds();
    let ack: Ack = serde_json::from_slice(&answer).map_err(|_| {
        Fail::fatal(failed(
            d,
            "the server's answer is not a bandwidth test answer".to_string(),
        ))
    })?;
    if ack.bytes != n {
        return Err(Fail::retry(failed(
            d,
            format!("the server counted {} of {n} bytes", ack.bytes),
        )));
    }
    Ok(Done {
        bytes: n,
        seconds,
        server_bytes: Some(ack.bytes),
        server_seconds: Some(ack.time),
    })
}

#[cfg(test)]
mod tests;
