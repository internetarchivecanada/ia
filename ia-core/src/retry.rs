//! Retries and their diagnostics: the standard backoff schedule, the
//! `Retry-After` reader, the transport retry middleware
//! ([`RetryMiddleware`]), and the counters every retry feeds
//! ([`RetryStats`]).
//!
//! [`RetryStats`] is a shared, lock-free (except for latency storage) counter
//! collection that records per-request and per-retry events. Callers snapshot
//! the state with [`RetryStats::summary`] and compute latency percentiles with
//! [`RetryStats::percentiles`].

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use reqwest_retry::policies::ExponentialBackoff;
use reqwest_retry::{
    default_on_request_failure, Jitter, RetryDecision, RetryPolicy, Retryable, RetryableStrategy,
};

/// Bounds of the standard retry schedule: the first retry waits up to
/// `STANDARD_MIN_DELAY`, each later one up to twice the previous, never more
/// than `STANDARD_MAX_DELAY`. Every retry loop in the crate that has no
/// caller-supplied bounds uses these.
pub(crate) const STANDARD_MIN_DELAY: Duration = Duration::from_secs(1);
pub(crate) const STANDARD_MAX_DELAY: Duration = Duration::from_secs(60);

/// The standard retry schedule: truncated exponential backoff with full
/// jitter. Retry `n` (1-based) waits a uniform random time between zero and
/// `min × 2^(n-1)`, never more than `max`. Past `retries` the policy says do
/// not retry; the loops here enforce their own budget, so that case yields
/// no wait at all.
///
/// The library asserts `min <= max`. The bounds are public fields on
/// `UploadOpts`, so a caller can set them the wrong way round; rather than
/// panic, the larger value wins and `min` becomes the cap, with a warning.
/// Build the policy through `UploadOpts::backoff` when the bounds come
/// from upload options.
pub(crate) fn backoff_policy(min: Duration, max: Duration, retries: u32) -> ExponentialBackoff {
    let max = if max < min {
        tracing::warn!(
            min_ms = min.as_millis() as u64,
            max_ms = max.as_millis() as u64,
            "retry_max_delay is below retry_min_delay; using retry_min_delay as the cap"
        );
        min
    } else {
        max
    };
    ExponentialBackoff::builder()
        .retry_bounds(min, max)
        .jitter(Jitter::Full)
        .build_with_max_retries(retries)
}

/// How long to wait before the next attempt, given how many retries have
/// already been made. Zero when the policy's own budget is spent.
///
/// The policy returns an absolute instant; the wait is that instant minus
/// now. Two `SystemTime::now()` calls are involved, and the wall clock can
/// step between them, so the result is clipped to the policy's cap.
pub(crate) fn backoff_wait(policy: &ExponentialBackoff, n_past_retries: u32) -> Duration {
    match policy.should_retry(std::time::SystemTime::now(), n_past_retries) {
        RetryDecision::Retry { execute_after } => execute_after
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default()
            .min(policy.max_retry_interval),
        RetryDecision::DoNotRetry => Duration::ZERO,
    }
}

/// The server's own instruction on how long to wait, if the failed response
/// carried a `Retry-After` header (seconds, or an HTTP date). A pure read:
/// whether the wait is taken is the caller's decision, made after the
/// response is classified.
pub(crate) fn retry_after_wait(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    crate::retry::extract_retry_after(headers).map(Duration::from_secs)
}

/// The wait before a retry: the server's `Retry-After` when it gave one,
/// honored as given (`0` means re-send at once; a value above the
/// schedule's cap is still waited out in full, with a warning so it shows
/// up in `--log`), otherwise the schedule's draw for this retry.
pub(crate) fn wait_before_retry(
    retry_after: Option<Duration>,
    policy: &ExponentialBackoff,
    n_past_retries: u32,
) -> Duration {
    match retry_after {
        Some(wait) => {
            if wait > policy.max_retry_interval {
                tracing::warn!(
                    retry_after_s = wait.as_secs(),
                    cap_s = policy.max_retry_interval.as_secs(),
                    "server asked for a Retry-After above the backoff cap; honoring it as given"
                );
            }
            wait
        }
        None => backoff_wait(policy, n_past_retries),
    }
}

/// Shortest wait before a request answered `429` is sent again, whatever
/// the response's `Retry-After` says. A `Retry-After: 0` would otherwise
/// have every caller resend at once, as often as the server answers.
pub const RATE_LIMIT_MIN_WAIT: Duration = Duration::from_secs(1);

/// Longest single wait after a `429`. A `Retry-After` above this is not
/// waited out: the request fails at once with
/// [`crate::error::IaError::RateLimited`], naming the wait the server asked
/// for. Resending sooner would ignore the server; sleeping longer unattended
/// cannot be told from a hang.
pub const RATE_LIMIT_MAX_WAIT: Duration = Duration::from_secs(600);

/// Resends after a `429` for a single request that no option sets: a
/// Tasks API read, a metadata read, a login or key check. The same three
/// as search and the transport's budget for a `5xx`.
pub const RATE_LIMIT_RETRIES: u32 = 3;

/// Resends after a `429` for one item of a batch command that pauses every
/// worker on a `429` (`ia-cli metadata export`, `modify`, `import`, and the
/// `ia-cli account` lookups and locks). Ten, as `ia-cli tasks submit` and
/// `ia-cli upload`, the other batch commands: one item in a long run should
/// outlast a longer throttle than an interactive command.
pub const BATCH_RATE_LIMIT_RETRIES: u32 = 10;

/// Whether a `Retry-After` of `retry_after_secs` is above
/// [`RATE_LIMIT_MAX_WAIT`]: the 429 rule does not wait it out, and a batch
/// stops ([`crate::rate_limit::RateLimiter::stop`]).
pub fn is_over_rate_limit_cap(retry_after_secs: u64) -> bool {
    Duration::from_secs(retry_after_secs) > RATE_LIMIT_MAX_WAIT
}

/// The wait before resending a request answered `429`, on `policy`'s
/// schedule, or `None` when the server asked for more than
/// [`RATE_LIMIT_MAX_WAIT`]. Does not check a budget.
///
/// `retry_after_secs` is the response's `Retry-After` in seconds, 0 when it
/// had none. A positive value is the wait, at least
/// [`RATE_LIMIT_MIN_WAIT`]. 0 (absent, or sent as 0) is no instruction: the
/// wait is [`RATE_LIMIT_MIN_WAIT`] plus the schedule's draw for this retry,
/// so it is never under the floor and still spread out (the schedule's
/// first draw is at most 1 s, which the floor alone would turn into exactly
/// 1 s for every client).
pub(crate) fn rate_limit_wait(
    retry_after_secs: u64,
    policy: &ExponentialBackoff,
    n_past_retries: u32,
) -> Option<Duration> {
    let wait = if retry_after_secs > 0 {
        let asked = Duration::from_secs(retry_after_secs);
        if is_over_rate_limit_cap(retry_after_secs) {
            tracing::warn!(
                retry_after_s = retry_after_secs,
                cap_s = RATE_LIMIT_MAX_WAIT.as_secs(),
                "server asked for a Retry-After above the 429 cap; not retrying"
            );
            return None;
        }
        asked.max(RATE_LIMIT_MIN_WAIT)
    } else {
        RATE_LIMIT_MIN_WAIT + backoff_wait(policy, n_past_retries)
    };
    Some(wait)
}

/// How a request answered `429` (HTTP Too Many Requests) is retried: the
/// one rule every `429` in the crate follows, except the IA-S3 upload
/// path, which retries `503 SlowDown` and `429` together.
///
/// - A positive `Retry-After` is the wait.
/// - Without one (or with `Retry-After: 0`), [`RATE_LIMIT_MIN_WAIT`] (1 s)
///   plus the standard schedule's draw: random, up to a cap that doubles
///   from 1 s to 60 s.
/// - Never less than [`RATE_LIMIT_MIN_WAIT`] (1 s).
/// - A `Retry-After` above [`RATE_LIMIT_MAX_WAIT`] (10 minutes) is not
///   waited: the request fails with the server's value.
/// - At most `retries` resends.
///
/// ```
/// use std::time::Duration;
/// use ia_core::retry::RateLimitRetry;
///
/// let rule = RateLimitRetry::new(3);
/// assert_eq!(rule.next_wait(5, 0), Some(Duration::from_secs(5)));
/// let first = rule.next_wait(0, 0).unwrap(); // no header: 1 s + up to 1 s
/// assert!(first >= Duration::from_secs(1) && first <= Duration::from_secs(2));
/// assert_eq!(rule.next_wait(3600, 0), None); // above the cap
/// assert_eq!(rule.next_wait(5, 3), None); // budget spent
/// ```
#[derive(Debug, Clone, Copy)]
pub struct RateLimitRetry {
    retries: u32,
    policy: ExponentialBackoff,
}

impl RateLimitRetry {
    /// The rule with a budget of `retries` resends.
    pub fn new(retries: u32) -> Self {
        Self {
            retries,
            policy: backoff_policy(STANDARD_MIN_DELAY, STANDARD_MAX_DELAY, retries),
        }
    }

    /// The budget of resends.
    pub fn retries(&self) -> u32 {
        self.retries
    }

    /// The wait before resend number `n_past_retries + 1`, given the
    /// `Retry-After` of the `429` in seconds (0 when it had none); `None`
    /// when the budget is spent or the server asked for more than
    /// [`RATE_LIMIT_MAX_WAIT`].
    pub fn next_wait(&self, retry_after_secs: u64, n_past_retries: u32) -> Option<Duration> {
        if n_past_retries >= self.retries {
            return None;
        }
        rate_limit_wait(retry_after_secs, &self.policy, n_past_retries)
    }
}

/// Run `request` until it ends in something other than
/// [`crate::error::IaError::RateLimited`], resending under `rule`. Before
/// each resend `on_wait` is called with the wait and the resend's number
/// (1-based). When the rule says stop, the last `RateLimited` is returned.
///
/// For a single request. Batch workers that pause together use
/// [`crate::rate_limit::RateLimiter::retry`].
pub async fn retry_rate_limited<T, F, Fut>(
    rule: RateLimitRetry,
    mut request: F,
    mut on_wait: impl FnMut(Duration, u32),
) -> crate::error::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = crate::error::Result<T>>,
{
    let mut n_past_retries: u32 = 0;
    loop {
        match request().await {
            Err(crate::error::IaError::RateLimited { retry_after }) => {
                let Some(wait) = rule.next_wait(retry_after, n_past_retries) else {
                    return Err(crate::error::IaError::RateLimited { retry_after });
                };
                n_past_retries += 1;
                tracing::warn!(
                    retry = n_past_retries,
                    retries = rule.retries(),
                    wait_ms = wait.as_millis() as u64,
                    retry_after_s = retry_after,
                    "rate limited (429), retrying"
                );
                on_wait(wait, n_past_retries);
                tokio::time::sleep(wait).await;
            }
            other => return other,
        }
    }
}

/// `wait` in whole seconds, rounded up, for the pauses and messages that
/// count seconds.
pub fn whole_secs_up(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
}

/// Lock-free counters and latency samples for HTTP retry diagnostics.
///
/// Create one instance per [`crate::client::IaClient`] and pass it (via
/// `Arc`) to middleware so every request and retry is recorded.
#[derive(Debug)]
pub struct RetryStats {
    /// HTTP requests sent: one per attempt through the client's middleware
    /// ([`TimingMiddleware`] sits inside the retry loop), and one per
    /// exchange recorded with [`RetryStats::record_exchange`] (each
    /// `/download/` request, redirect hop and resend).
    requests_total: AtomicU64,
    /// Total retries made: resends by [`RetryMiddleware`], whatever the
    /// cause (a 5xx or a connect failure), and the download loops' resends
    /// (recorded with [`RetryStats::record_retry`]). An answer that was not
    /// resent is not a retry.
    retries_total: AtomicU64,
    /// Number of 429 responses received.
    status_429_count: AtomicU64,
    /// Number of 5xx responses received.
    status_5xx_count: AtomicU64,
    /// Accumulated `Retry-After` wait time in milliseconds.
    total_retry_wait_ms: AtomicU64,
    /// True while at least one request is currently rate-limited.
    /// Used in verbosity-0 mode to deduplicate log emissions.
    currently_rate_limited: AtomicBool,
    /// Diagnostic verbosity level set once at startup.
    /// 0 = warn on first rate-limit only; 1+ = info per event.
    verbosity: AtomicU8,
    /// Per-request round-trip latencies in milliseconds, unsorted.
    /// Sorted on read to compute percentiles.
    latencies_ms: Mutex<Vec<u64>>,
}

/// Point-in-time snapshot of [`RetryStats`] counters.
#[derive(Debug, Clone)]
pub struct RetrySummary {
    pub requests_total: u64,
    pub retries_total: u64,
    pub status_429_count: u64,
    pub status_5xx_count: u64,
    pub total_retry_wait: Duration,
}

/// Latency percentiles computed from recorded request durations.
#[derive(Debug, Clone)]
pub struct Percentiles {
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
}

impl RetryStats {
    /// Create a new, zeroed [`RetryStats`] with the given verbosity level.
    pub fn new(verbosity: u8) -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            retries_total: AtomicU64::new(0),
            status_429_count: AtomicU64::new(0),
            status_5xx_count: AtomicU64::new(0),
            total_retry_wait_ms: AtomicU64::new(0),
            currently_rate_limited: AtomicBool::new(false),
            verbosity: AtomicU8::new(verbosity),
            latencies_ms: Mutex::new(Vec::new()),
        }
    }

    /// Record a completed request with its round-trip latency.
    ///
    /// Increments `requests_total` and appends the latency sample for
    /// percentile computation. Does **not** clear `currently_rate_limited` —
    /// in concurrent batches, an unrelated successful request must not reset
    /// the dedup flag while another task is still being rate-limited.
    pub fn record_request(&self, latency: Duration) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);

        let ms = latency.as_millis() as u64;
        if let Ok(mut guard) = self.latencies_ms.lock() {
            guard.push(ms);
        }

        tracing::debug!(latency_ms = ms, "request completed");
    }

    /// Record a 429 rate-limit event (NOT a middleware retry).
    ///
    /// Increments `status_429_count` and accumulates `Retry-After` wait time.
    /// Does NOT increment `retries_total` because 429s are handled by the
    /// application layer, not retried by middleware.
    ///
    /// Logging behaviour:
    /// - verbosity >= 1: emits `tracing::info!` for every event.
    /// - verbosity 0: emits `tracing::warn!` only on the first rate-limit
    ///   (`false -> true` transition of `currently_rate_limited`).
    pub fn record_rate_limit(&self, status: u16, retry_after: Option<u64>, url_path: &str) {
        self.status_429_count.fetch_add(1, Ordering::Relaxed);

        if let Some(secs) = retry_after {
            self.total_retry_wait_ms
                .fetch_add(secs.saturating_mul(1_000), Ordering::Relaxed);
        }

        let verbosity = self.verbosity.load(Ordering::Relaxed);
        if verbosity >= 1 {
            tracing::info!(
                status,
                retry_after_secs = retry_after,
                url_path,
                "rate-limited by server"
            );
        } else {
            // Deduplicate: only log on the false→true transition.
            let was_limited = self.currently_rate_limited.swap(true, Ordering::Relaxed);
            if !was_limited {
                tracing::warn!(
                    status,
                    retry_after_secs = retry_after,
                    url_path,
                    "rate-limited by server"
                );
            }
        }
    }

    /// Record a 5xx answer.
    ///
    /// Increments `status_5xx_count` and emits `tracing::info!` regardless
    /// of verbosity level. Whether the request is resent is decided later,
    /// by [`RetryMiddleware`] (the budget may be spent, and the write client
    /// never resends a 5xx), so this does not count a retry; see
    /// [`RetryStats::record_retry`].
    pub fn record_server_error(&self, status: u16, url_path: &str) {
        self.status_5xx_count.fetch_add(1, Ordering::Relaxed);

        tracing::info!(status, url_path, "server error");
    }

    /// Record one HTTP exchange sent outside the [`crate::IaClient`]
    /// middleware stack, such as a `/download/` request or one hop of its
    /// redirect chain.
    ///
    /// Counts the request and its latency (to the response headers, or to
    /// the failure) like [`TimingMiddleware`] does, and a 429 or 5xx answer
    /// like the retry strategy does. Whether the request is resent is the
    /// caller's decision; record that with [`RetryStats::record_retry`].
    pub fn record_exchange(&self, latency: Duration, response: Option<&reqwest::Response>) {
        self.record_request(latency);
        let Some(response) = response else {
            return;
        };
        let status = response.status().as_u16();
        let url_path = response.url().path();
        if status == 429 {
            self.record_rate_limit(status, extract_retry_after(response.headers()), url_path);
        } else if status >= 500 {
            self.record_server_error(status, url_path);
        }
    }

    /// Record one retry: a request that is about to be resent.
    ///
    /// Called by [`RetryMiddleware`] once it has decided to resend, so
    /// `retries_total` counts resends made, not failures seen.
    pub fn record_retry(&self) {
        self.retries_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns `true` if any retry, rate-limit or server-error event has
    /// been recorded.
    pub fn had_retries(&self) -> bool {
        self.retries_total.load(Ordering::Relaxed) > 0
            || self.status_429_count.load(Ordering::Relaxed) > 0
            || self.status_5xx_count.load(Ordering::Relaxed) > 0
    }

    /// Return a point-in-time snapshot of all counters.
    pub fn summary(&self) -> RetrySummary {
        RetrySummary {
            requests_total: self.requests_total.load(Ordering::Relaxed),
            retries_total: self.retries_total.load(Ordering::Relaxed),
            status_429_count: self.status_429_count.load(Ordering::Relaxed),
            status_5xx_count: self.status_5xx_count.load(Ordering::Relaxed),
            total_retry_wait: Duration::from_millis(
                self.total_retry_wait_ms.load(Ordering::Relaxed),
            ),
        }
    }

    /// Compute latency percentiles from all recorded request durations.
    ///
    /// Returns `None` when no requests have been recorded. Sorts the
    /// latency samples in place (inside the mutex) on each call.
    pub fn percentiles(&self) -> Option<Percentiles> {
        let mut guard = self.latencies_ms.lock().ok()?;
        if guard.is_empty() {
            return None;
        }
        guard.sort_unstable();
        let n = guard.len();

        // Nearest-rank method: rank = ceil(pct/100 * n), 0-based idx = rank - 1.
        // Clamped to [0, n-1] to guard against floating-point rounding.
        let idx = |pct: f64| -> usize {
            let rank = (pct / 100.0 * n as f64).ceil() as usize;
            rank.saturating_sub(1).min(n - 1)
        };

        Some(Percentiles {
            p50_ms: guard[idx(50.0)],
            p95_ms: guard[idx(95.0)],
            p99_ms: guard[idx(99.0)],
        })
    }
}

/// Send `req` once and record the exchange in `stats`
/// ([`RetryStats::record_exchange`]).
///
/// For transports outside the [`crate::IaClient`] middleware stack (the
/// download transport), so that their requests appear in the same
/// diagnostics as the client's.
pub(crate) async fn send_recorded(
    stats: &RetryStats,
    req: reqwest::RequestBuilder,
) -> std::result::Result<reqwest::Response, reqwest::Error> {
    let started = Instant::now();
    let sent = req.send().await;
    stats.record_exchange(started.elapsed(), sent.as_ref().ok());
    sent
}

/// Whether this `reqwest::Error` represents a transient body-read / decode
/// failure that can be retried once the response has been returned.
///
/// The retry middleware (`RetryMiddleware`) only sees the initial response
/// status and send-level transport failures. Once it hands the response off
/// to caller code, any failure reading the body (`bytes_stream`, `.json`,
/// `.text`, `.bytes`) bypasses the middleware entirely — `is_body()` and
/// `is_decode()` cover those cases. Request-level timeouts that fire after
/// a successful response header are also worth retrying here.
///
/// Returns `false` for definite connection/transport errors that the
/// middleware should have already handled.
pub fn is_retryable_body_error(err: &reqwest::Error) -> bool {
    err.is_body() || err.is_decode() || err.is_timeout()
}

/// Parse the `Retry-After` header as a number of seconds.
///
/// Accepts both forms the header allows: a non-negative integer number of
/// seconds, or an HTTP date, which becomes the whole seconds from now until
/// that date (zero when the date has passed). Returns `None` if the header
/// is missing or is neither form.
pub fn extract_retry_after(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(secs);
    }
    // The other form the header allows: an HTTP date. A date already past
    // means "now", that is, zero seconds.
    let when = httpdate::parse_http_date(value).ok()?;
    Some(
        when.duration_since(std::time::SystemTime::now())
            .map(|d| d.as_secs())
            .unwrap_or(0),
    )
}

/// Retry strategy that records diagnostics before delegating retry decisions.
///
/// Implements [`RetryableStrategy`] from `reqwest-retry`. Classifies responses
/// and records retry events to the shared [`RetryStats`]. The actual
/// retry/don't-retry decision follows the same logic as the default strategy.
pub struct LoggingRetryStrategy {
    stats: Arc<RetryStats>,
}

impl LoggingRetryStrategy {
    /// Create a new strategy backed by the given stats.
    pub fn new(stats: Arc<RetryStats>) -> Self {
        Self { stats }
    }
}

impl RetryableStrategy for LoggingRetryStrategy {
    fn handle(
        &self,
        res: &Result<reqwest::Response, reqwest_middleware::Error>,
    ) -> Option<Retryable> {
        match res {
            Ok(response) => {
                let status = response.status().as_u16();
                let retry_after = extract_retry_after(response.headers());
                let url_path = response.url().path();

                if status == 429 {
                    self.stats.record_rate_limit(status, retry_after, url_path);
                    None // Don't retry — caller handles via IaError::RateLimited
                } else if status >= 500 {
                    self.stats.record_server_error(status, url_path);
                    Some(Retryable::Transient)
                } else if status >= 400 {
                    Some(Retryable::Fatal)
                } else {
                    None // success
                }
            }
            Err(error) => default_on_request_failure(error),
        }
    }
}

/// Retry strategy for non-idempotent requests: connect failures only.
///
/// Metadata writes and task submissions must never be replayed on a 5xx,
/// because the server can apply the change and then fail the response. A
/// connection that was never established is different: the request did not
/// reach the server, so there is nothing to apply twice and retrying is
/// safe.
///
/// Anything that got as far as a response, or failed after the connection
/// was up, returns `None` and surfaces to the caller.
pub struct ConnectOnlyRetryStrategy {
    stats: Arc<RetryStats>,
}

impl ConnectOnlyRetryStrategy {
    /// Create a new strategy backed by the given stats.
    pub fn new(stats: Arc<RetryStats>) -> Self {
        Self { stats }
    }
}

impl RetryableStrategy for ConnectOnlyRetryStrategy {
    fn handle(
        &self,
        res: &Result<reqwest::Response, reqwest_middleware::Error>,
    ) -> Option<Retryable> {
        match res {
            // A response arrived. Whatever its status, the server saw the
            // request, so replaying it risks applying the write twice.
            Ok(response) => {
                let status = response.status().as_u16();
                if status >= 500 {
                    self.stats
                        .record_server_error(status, response.url().path());
                }
                None
            }
            Err(reqwest_middleware::Error::Reqwest(e)) if e.is_connect() => {
                Some(Retryable::Transient)
            }
            Err(_) => None,
        }
    }
}

/// Middleware that records each HTTP request and its latency.
///
/// [`crate::IaClient`] places it inside the retry middleware, so every
/// attempt is one request, timed from send to response headers (no retry
/// waits included).
pub struct TimingMiddleware {
    stats: Arc<RetryStats>,
}

impl TimingMiddleware {
    /// Create a new timing middleware backed by the given stats.
    pub fn new(stats: Arc<RetryStats>) -> Self {
        Self { stats }
    }
}

#[async_trait::async_trait]
impl reqwest_middleware::Middleware for TimingMiddleware {
    async fn handle(
        &self,
        req: reqwest::Request,
        extensions: &mut http::Extensions,
        next: reqwest_middleware::Next<'_>,
    ) -> reqwest_middleware::Result<reqwest::Response> {
        let start = Instant::now();
        let result = next.run(req, extensions).await;
        self.stats.record_request(start.elapsed());
        result
    }
}

/// The transport retry middleware: the library's loop with a wait that
/// follows `Retry-After`.
///
/// `reqwest-retry`'s `RetryTransientMiddleware` computes every wait from its
/// `RetryPolicy`, whose `should_retry(start_time, n_past_retries)` never
/// sees the response, so a 5xx retried by it cannot follow the server's
/// `Retry-After` by construction of that trait. This middleware keeps the
/// pieces of that crate that do fit (the [`RetryableStrategy`] classifier
/// and the [`ExponentialBackoff`] schedule) and owns the loop: clone the
/// request, run it, classify the result, and before a retry sleep the
/// server's `Retry-After` when the response carried one, otherwise the
/// schedule's draw (`wait_before_retry`). The budget is the policy's.
///
/// A 429 is left to the strategy, which does not retry it: the application
/// layer turns it into [`crate::error::IaError::RateLimited`] and pauses
/// every concurrent worker through the shared `RateLimiter`.
///
/// A request whose body cannot be cloned (a streaming body) is sent once;
/// there is nothing to resend.
///
/// With [`RetryMiddleware::with_stats`], each resend is counted in
/// [`RetryStats::record_retry`].
pub struct RetryMiddleware<S> {
    policy: ExponentialBackoff,
    strategy: S,
    stats: Option<Arc<RetryStats>>,
}

impl<S> std::fmt::Debug for RetryMiddleware<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetryMiddleware")
            .field("policy", &self.policy)
            .field("strategy", &std::any::type_name::<S>())
            .finish()
    }
}

impl<S> RetryMiddleware<S> {
    /// A middleware retrying what `strategy` classifies as transient, on
    /// `policy`'s schedule and budget, honoring `Retry-After`.
    pub fn new(policy: ExponentialBackoff, strategy: S) -> Self {
        Self {
            policy,
            strategy,
            stats: None,
        }
    }

    /// Count every resend this middleware makes in `stats`.
    #[must_use]
    pub fn with_stats(mut self, stats: Arc<RetryStats>) -> Self {
        self.stats = Some(stats);
        self
    }
}

#[async_trait::async_trait]
impl<S> reqwest_middleware::Middleware for RetryMiddleware<S>
where
    S: RetryableStrategy + Send + Sync + 'static,
{
    async fn handle(
        &self,
        req: reqwest::Request,
        extensions: &mut http::Extensions,
        next: reqwest_middleware::Next<'_>,
    ) -> reqwest_middleware::Result<reqwest::Response> {
        let mut n_past_retries: u32 = 0;
        loop {
            let Some(attempt) = req.try_clone() else {
                // One attempt; still classified so the counters see it.
                let result = next.run(req, extensions).await;
                self.strategy.handle(&result);
                return result;
            };
            let result = next.clone().run(attempt, extensions).await;

            if !matches!(self.strategy.handle(&result), Some(Retryable::Transient)) {
                return result;
            }
            let budget_spent = self
                .policy
                .max_n_retries
                .is_some_and(|max| n_past_retries >= max);
            if budget_spent {
                return result;
            }

            let (status, retry_after) = match &result {
                Ok(response) => (
                    Some(response.status().as_u16()),
                    retry_after_wait(response.headers()),
                ),
                Err(_) => (None, None),
            };
            let wait = if status == Some(429) {
                // The one 429 rule: a floor of 1 s, and a Retry-After above
                // the cap ends the retries instead of being waited out.
                let secs = retry_after.map_or(0, |d| d.as_secs());
                match rate_limit_wait(secs, &self.policy, n_past_retries) {
                    Some(wait) => wait,
                    None => return result,
                }
            } else {
                wait_before_retry(retry_after, &self.policy, n_past_retries)
            };
            // The failed response (its body unread) would otherwise hold its
            // connection for the whole wait, which a Retry-After can make long.
            drop(result);
            // At warn, as the library's middleware logged by default and as the
            // download loop does: with the default log filter a user sees why
            // the command is sitting in a wait.
            tracing::warn!(
                url = %req.url(),
                status,
                retry = n_past_retries + 1,
                wait_ms = wait.as_millis() as u64,
                retry_after = retry_after.is_some(),
                "transient failure, retrying"
            );
            if let Some(stats) = &self.stats {
                stats.record_retry();
            }
            tokio::time::sleep(wait).await;
            n_past_retries += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // ── RateLimitRetry ───────────────────────────────────────────────────────

    #[test]
    fn rate_limit_rule_honours_a_positive_retry_after() {
        let rule = RateLimitRetry::new(3);
        assert_eq!(rule.next_wait(7, 0), Some(Duration::from_secs(7)));
        assert_eq!(rule.next_wait(600, 2), Some(Duration::from_secs(600)));
    }

    /// `Retry-After: 0` (or none) is 1 s plus the schedule's draw.
    #[test]
    fn rate_limit_rule_floors_zero_and_uses_the_schedule() {
        let rule = RateLimitRetry::new(10);
        for n in 0..10 {
            let wait = rule.next_wait(0, n).expect("within budget");
            let cap = STANDARD_MIN_DELAY
                .saturating_mul(2u32.saturating_pow(n))
                .min(STANDARD_MAX_DELAY);
            assert!(wait >= RATE_LIMIT_MIN_WAIT, "retry {n}: {wait:?}");
            assert!(
                wait <= RATE_LIMIT_MIN_WAIT + cap,
                "retry {n}: {wait:?} > 1 s + {cap:?}"
            );
        }
    }

    /// The first resend without a header is spread over 1 to 2 s, not
    /// always exactly 1 s, so clients throttled together do not resend
    /// together.
    #[test]
    fn rate_limit_rule_first_wait_without_a_header_is_jittered() {
        let rule = RateLimitRetry::new(3);
        let waits: std::collections::BTreeSet<Duration> =
            (0..50).filter_map(|_| rule.next_wait(0, 0)).collect();
        assert!(waits.len() > 1, "every first wait was {waits:?}");
        assert!(waits
            .iter()
            .all(|w| *w >= RATE_LIMIT_MIN_WAIT && *w <= Duration::from_secs(2)));
    }

    /// A positive `Retry-After` under the floor is raised to it.
    #[test]
    fn rate_limit_rule_never_waits_under_the_floor() {
        assert_eq!(
            rate_limit_wait(
                1,
                &backoff_policy(STANDARD_MIN_DELAY, STANDARD_MAX_DELAY, 3),
                0
            ),
            Some(RATE_LIMIT_MIN_WAIT)
        );
    }

    #[test]
    fn rate_limit_rule_does_not_wait_above_the_cap() {
        let rule = RateLimitRetry::new(3);
        assert_eq!(rule.next_wait(601, 0), None);
        assert_eq!(rule.next_wait(3600, 0), None);
    }

    #[test]
    fn rate_limit_rule_stops_at_the_budget() {
        assert_eq!(RateLimitRetry::new(0).next_wait(1, 0), None);
        let rule = RateLimitRetry::new(3);
        assert!(rule.next_wait(1, 2).is_some());
        assert_eq!(rule.next_wait(1, 3), None);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_rate_limited_resends_then_returns_the_last_error() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let mut waits = Vec::new();
        let result: crate::error::Result<()> = retry_rate_limited(
            RateLimitRetry::new(2),
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(crate::error::IaError::RateLimited { retry_after: 4 }) }
            },
            |wait, n| waits.push((wait, n)),
        )
        .await;
        assert!(matches!(
            result,
            Err(crate::error::IaError::RateLimited { retry_after: 4 })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            waits,
            vec![(Duration::from_secs(4), 1), (Duration::from_secs(4), 2)]
        );
    }

    /// A strategy that retries a 429 (as the self-updater's does) gets the
    /// 429 rule from the middleware: `Retry-After: 0` waits the 1 s floor,
    /// and a `Retry-After` above the cap ends the retries at once.
    #[tokio::test]
    async fn middleware_applies_the_429_rule() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let client = |max| {
            reqwest_middleware::ClientBuilder::new(reqwest::Client::new())
                .with(RetryMiddleware::new(
                    backoff_policy(STANDARD_MIN_DELAY, STANDARD_MAX_DELAY, max),
                    reqwest_retry::DefaultRetryableStrategy,
                ))
                .build()
        };

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let started = Instant::now();
        let resp = client(3).get(server.uri()).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(
            started.elapsed() >= RATE_LIMIT_MIN_WAIT,
            "Retry-After: 0 was resent after {:?}",
            started.elapsed()
        );

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
            .expect(1)
            .mount(&server)
            .await;
        let resp = client(3).get(server.uri()).send().await.unwrap();
        assert_eq!(resp.status(), 429);
        server.verify().await;
    }

    #[test]
    fn whole_secs_up_rounds_up() {
        assert_eq!(whole_secs_up(Duration::from_secs(2)), 2);
        assert_eq!(whole_secs_up(Duration::from_millis(1001)), 2);
        assert_eq!(whole_secs_up(Duration::ZERO), 0);
    }

    // ── ConnectOnlyRetryStrategy ─────────────────────────────────────────────

    /// A connection that was never established is safe to replay: the request
    /// did not reach the server, so there is nothing to apply twice.
    #[tokio::test]
    async fn connect_only_retries_a_connect_failure() {
        // Port 1 on loopback: nothing listens, so this is a genuine connect
        // error rather than a synthesised one.
        let err = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("connecting to a dead port should fail");
        assert!(err.is_connect(), "expected a connect error, got: {err:?}");

        let strategy = ConnectOnlyRetryStrategy::new(Arc::new(RetryStats::new(0)));
        let decision = strategy.handle(&Err(reqwest_middleware::Error::Reqwest(err)));

        assert!(
            matches!(decision, Some(Retryable::Transient)),
            "connect failures must be retried"
        );
    }

    /// A 5xx means the server saw the request. Replaying it could apply a
    /// metadata patch or queue a task a second time.
    #[tokio::test]
    async fn connect_only_does_not_retry_a_server_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let response = reqwest::Client::new()
            .post(server.uri())
            .send()
            .await
            .expect("request should complete");
        assert_eq!(response.status().as_u16(), 503);

        let strategy = ConnectOnlyRetryStrategy::new(Arc::new(RetryStats::new(0)));
        let decision = strategy.handle(&Ok(response));

        assert!(
            decision.is_none(),
            "a 5xx must not be retried on a write path"
        );
    }

    // ── Task 1: RetryStats core ──────────────────────────────────────────────

    #[test]
    fn new_stats_are_zero() {
        let stats = RetryStats::new(0);
        let s = stats.summary();
        assert_eq!(s.requests_total, 0);
        assert_eq!(s.retries_total, 0);
        assert_eq!(s.status_429_count, 0);
        assert_eq!(s.status_5xx_count, 0);
        assert_eq!(s.total_retry_wait.as_millis(), 0);
        assert!(!stats.had_retries());
    }

    #[test]
    fn record_request_increments_total_and_tracks_latency() {
        let stats = RetryStats::new(0);
        stats.record_request(Duration::from_millis(50));
        stats.record_request(Duration::from_millis(150));
        let s = stats.summary();
        assert_eq!(s.requests_total, 2);
    }

    #[test]
    fn record_rate_limit_429_increments_counters() {
        let stats = RetryStats::new(0);
        stats.record_rate_limit(429, Some(30), "/metadata/test");
        let s = stats.summary();
        assert_eq!(s.retries_total, 0, "429s are not middleware retries");
        assert_eq!(s.status_429_count, 1);
        assert_eq!(s.status_5xx_count, 0);
        assert_eq!(s.total_retry_wait, Duration::from_secs(30));
        assert!(stats.had_retries(), "had_retries includes rate limits");
    }

    #[test]
    fn record_server_error_increments_counters() {
        let stats = RetryStats::new(0);
        stats.record_server_error(503, "/metadata/test");
        let s = stats.summary();
        assert_eq!(s.retries_total, 0, "a 5xx answer is not itself a retry");
        assert_eq!(s.status_429_count, 0);
        assert_eq!(s.status_5xx_count, 1);
        assert!(stats.had_retries(), "had_retries includes server errors");
    }

    #[tokio::test]
    async fn record_exchange_classifies_the_answer() {
        let server = wiremock::MockServer::start().await;
        for (route, status) in [("/ok", 200), ("/busy", 429), ("/down", 502)] {
            wiremock::Mock::given(wiremock::matchers::path(route))
                .respond_with(
                    wiremock::ResponseTemplate::new(status).insert_header("retry-after", "7"),
                )
                .mount(&server)
                .await;
        }
        let stats = RetryStats::new(0);
        let http = reqwest::Client::new();
        for route in ["/ok", "/busy", "/down"] {
            let resp = send_recorded(&stats, http.get(format!("{}{route}", server.uri())))
                .await
                .unwrap();
            assert_eq!(resp.url().path(), route);
        }
        let failed = send_recorded(&stats, http.get("http://127.0.0.1:1/")).await;
        assert!(failed.is_err());

        let s = stats.summary();
        assert_eq!(s.requests_total, 4, "a failed send is a request too");
        assert_eq!(s.status_429_count, 1);
        assert_eq!(s.status_5xx_count, 1);
        assert_eq!(s.total_retry_wait, Duration::from_secs(7), "only the 429's");
        assert_eq!(s.retries_total, 0, "resends are the caller's to record");
        assert_eq!(stats.percentiles().map(|_| ()), Some(()));
    }

    #[test]
    fn record_retry_increments_retries_total() {
        let stats = RetryStats::new(0);
        stats.record_retry();
        let s = stats.summary();
        assert_eq!(s.retries_total, 1);
        assert_eq!(s.status_5xx_count, 0);
        assert!(stats.had_retries());
    }

    #[test]
    fn record_rate_limit_429_without_retry_after() {
        let stats = RetryStats::new(0);
        stats.record_rate_limit(429, None, "/metadata/test");
        let s = stats.summary();
        assert_eq!(s.retries_total, 0);
        assert_eq!(s.status_429_count, 1);
        assert_eq!(s.total_retry_wait, Duration::ZERO);
    }

    #[test]
    fn multiple_events_accumulate() {
        let stats = RetryStats::new(0);
        stats.record_rate_limit(429, Some(10), "/metadata/a");
        stats.record_rate_limit(429, Some(20), "/metadata/b");
        stats.record_server_error(500, "/metadata/c");
        stats.record_retry();
        let s = stats.summary();
        assert_eq!(s.retries_total, 1, "only resends count as retries");
        assert_eq!(s.status_429_count, 2);
        assert_eq!(s.status_5xx_count, 1);
        assert_eq!(s.total_retry_wait, Duration::from_secs(30));
    }

    // ── Task 2: Percentile edge cases ────────────────────────────────────────

    #[test]
    fn percentiles_none_when_no_requests() {
        let stats = RetryStats::new(0);
        assert!(stats.percentiles().is_none());
    }

    #[test]
    fn percentiles_single_request() {
        let stats = RetryStats::new(0);
        stats.record_request(Duration::from_millis(42));
        let p = stats.percentiles().expect("should have percentiles");
        assert_eq!(p.p50_ms, 42);
        assert_eq!(p.p95_ms, 42);
        assert_eq!(p.p99_ms, 42);
    }

    #[test]
    fn percentiles_multiple_requests() {
        let stats = RetryStats::new(0);
        for ms in 1u64..=100 {
            stats.record_request(Duration::from_millis(ms));
        }
        let p = stats.percentiles().expect("should have percentiles");
        assert_eq!(p.p50_ms, 50);
        assert_eq!(p.p95_ms, 95);
        assert_eq!(p.p99_ms, 99);
    }

    #[test]
    fn percentiles_unsorted_input() {
        let stats = RetryStats::new(0);
        for ms in [500u64, 10, 200, 1] {
            stats.record_request(Duration::from_millis(ms));
        }
        // sorted: [1, 10, 200, 500]  n=4
        // Nearest-rank: rank = ceil(pct/100 * n), 0-based idx = rank - 1
        // p50 → ceil(0.50 * 4) = 2 → idx 1 → 10
        // p95 → ceil(0.95 * 4) = ceil(3.8) = 4 → idx 3 → 500
        // p99 → ceil(0.99 * 4) = ceil(3.96) = 4 → idx 3 → 500
        let p = stats.percentiles().expect("should have percentiles");
        assert_eq!(p.p50_ms, 10, "p50 should be 10");
        assert_eq!(p.p95_ms, 500, "p95 should be 500");
        assert_eq!(p.p99_ms, 500, "p99 should be 500");
    }

    // ── Task 3: extract_retry_after ──────────────────────────────────────────

    #[test]
    fn extract_retry_after_numeric() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "120".parse().unwrap());
        assert_eq!(extract_retry_after(&headers), Some(120));
    }

    #[test]
    fn extract_retry_after_missing() {
        let headers = HeaderMap::new();
        assert_eq!(extract_retry_after(&headers), None);
    }

    /// The header's other form is an HTTP date. One already in the past
    /// means "now": zero seconds, not an unparseable value.
    #[test]
    fn extract_retry_after_past_http_date_is_zero() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "retry-after",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(extract_retry_after(&headers), Some(0));
    }

    #[test]
    fn extract_retry_after_zero() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "0".parse().unwrap());
        assert_eq!(extract_retry_after(&headers), Some(0));
    }

    // ── Task 4: LoggingRetryStrategy ─────────────────────────────────────────

    fn make_strategy() -> (Arc<RetryStats>, LoggingRetryStrategy) {
        let stats = Arc::new(RetryStats::new(0));
        let strategy = LoggingRetryStrategy::new(stats.clone());
        (stats, strategy)
    }

    #[test]
    fn strategy_200_returns_none() {
        use reqwest_retry::RetryableStrategy;
        let (_stats, strategy) = make_strategy();
        let response = http::Response::builder().status(200).body("").unwrap();
        let reqwest_resp = reqwest::Response::from(response);
        let result: Result<reqwest::Response, reqwest_middleware::Error> = Ok(reqwest_resp);
        assert!(strategy.handle(&result).is_none());
    }

    #[test]
    fn strategy_429_returns_none() {
        use reqwest_retry::RetryableStrategy;
        let (stats, strategy) = make_strategy();
        let response = http::Response::builder()
            .status(429)
            .header("retry-after", "60")
            .body("")
            .unwrap();
        let reqwest_resp = reqwest::Response::from(response);
        let result: Result<reqwest::Response, reqwest_middleware::Error> = Ok(reqwest_resp);
        assert!(
            strategy.handle(&result).is_none(),
            "429 should not be retried by middleware"
        );
        assert_eq!(stats.summary().status_429_count, 1);
        assert_eq!(stats.summary().total_retry_wait, Duration::from_secs(60));
    }

    #[test]
    fn strategy_503_returns_transient() {
        use reqwest_retry::{Retryable, RetryableStrategy};
        let (stats, strategy) = make_strategy();
        let response = http::Response::builder().status(503).body("").unwrap();
        let reqwest_resp = reqwest::Response::from(response);
        let result: Result<reqwest::Response, reqwest_middleware::Error> = Ok(reqwest_resp);
        assert!(matches!(
            strategy.handle(&result),
            Some(Retryable::Transient)
        ));
        assert_eq!(stats.summary().status_5xx_count, 1);
    }

    #[test]
    fn strategy_404_returns_fatal() {
        use reqwest_retry::{Retryable, RetryableStrategy};
        let (_stats, strategy) = make_strategy();
        let response = http::Response::builder().status(404).body("").unwrap();
        let reqwest_resp = reqwest::Response::from(response);
        let result: Result<reqwest::Response, reqwest_middleware::Error> = Ok(reqwest_resp);
        assert!(matches!(strategy.handle(&result), Some(Retryable::Fatal)));
    }

    #[test]
    fn strategy_429_no_retry_after_header() {
        use reqwest_retry::RetryableStrategy;
        let (stats, strategy) = make_strategy();
        let response = http::Response::builder().status(429).body("").unwrap();
        let reqwest_resp = reqwest::Response::from(response);
        let result: Result<reqwest::Response, reqwest_middleware::Error> = Ok(reqwest_resp);
        assert!(
            strategy.handle(&result).is_none(),
            "429 without retry-after should still not retry"
        );
        assert_eq!(stats.summary().total_retry_wait, Duration::ZERO);
    }
    // -- Retry-After forms --

    fn headers_with_retry_after(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("retry-after", value.parse().unwrap());
        h
    }

    #[test]
    fn retry_after_seconds() {
        assert_eq!(
            extract_retry_after(&headers_with_retry_after("120")),
            Some(120)
        );
        assert_eq!(
            extract_retry_after(&headers_with_retry_after(" 7 ")),
            Some(7)
        );
    }

    #[test]
    fn retry_after_http_date_in_the_future() {
        let when = std::time::SystemTime::now() + std::time::Duration::from_secs(30);
        let value = httpdate::fmt_http_date(when);
        let secs = extract_retry_after(&headers_with_retry_after(&value)).unwrap();
        assert!((29..=31).contains(&secs), "{secs}");
    }

    #[test]
    fn retry_after_http_date_in_the_past_is_zero() {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(300);
        let value = httpdate::fmt_http_date(when);
        assert_eq!(
            extract_retry_after(&headers_with_retry_after(&value)),
            Some(0)
        );
    }

    #[test]
    fn retry_after_garbage_is_none() {
        assert_eq!(extract_retry_after(&headers_with_retry_after("soon")), None);
        assert_eq!(extract_retry_after(&HeaderMap::new()), None);
    }

    // ── The standard schedule ──────────────────────────────────────────────

    const MIN: Duration = STANDARD_MIN_DELAY;
    const MAX: Duration = STANDARD_MAX_DELAY;

    /// The upper bound the schedule allows for retry number `n` (1-based):
    /// min × 2^(n-1), no more than max.
    fn upper_bound(n: u32) -> Duration {
        std::cmp::min(MAX, MIN * 2u32.saturating_pow(n - 1))
    }

    #[test]
    fn waits_never_exceed_the_schedule() {
        let policy = backoff_policy(MIN, MAX, 100);
        for retry in 1..=20u32 {
            for _ in 0..50 {
                let wait = backoff_wait(&policy, retry - 1);
                assert!(
                    wait <= upper_bound(retry),
                    "retry {retry}: {wait:?} > {:?}",
                    upper_bound(retry)
                );
            }
        }
    }

    #[test]
    fn waits_are_jittered() {
        let policy = backoff_policy(MIN, MAX, 100);
        let draws: Vec<Duration> = (0..1000).map(|_| backoff_wait(&policy, 6)).collect();
        let first = draws[0];
        assert!(
            draws.iter().any(|d| *d != first),
            "1000 draws were all {first:?}"
        );
        assert!(draws.iter().all(|d| *d <= MAX));
    }

    #[test]
    fn past_the_budget_the_wait_is_zero() {
        // The loop's own budget check ends the loop; the policy just says
        // "do not retry", which must not turn into a sleep.
        let policy = backoff_policy(MIN, MAX, 3);
        assert_eq!(backoff_wait(&policy, 3), Duration::ZERO);
        assert_eq!(backoff_wait(&policy, 50), Duration::ZERO);
    }

    /// The library asserts min <= max. Those bounds are public fields on
    /// `UploadOpts`, so a caller can set them the wrong way round; that
    /// must not panic. The larger value wins: min becomes the cap.
    #[test]
    fn min_above_max_does_not_panic_and_caps_at_min() {
        let policy = backoff_policy(Duration::from_secs(60), Duration::from_secs(1), 10);
        assert_eq!(policy.min_retry_interval, Duration::from_secs(60));
        assert_eq!(policy.max_retry_interval, Duration::from_secs(60));
        for n in 0..10 {
            assert!(backoff_wait(&policy, n) <= Duration::from_secs(60));
        }
    }

    #[test]
    fn millisecond_bounds_keep_tests_fast() {
        let policy = backoff_policy(Duration::from_millis(1), Duration::from_millis(2), 10);
        for n in 0..10 {
            assert!(backoff_wait(&policy, n) <= Duration::from_millis(2));
        }
    }
}
