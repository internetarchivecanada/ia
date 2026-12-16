use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

use crate::error::{IaError, Result};
use crate::retry::{is_over_rate_limit_cap, whole_secs_up, RateLimitRetry};

/// Shared rate limiter for batch commands (metadata export, modify and
/// import, account, tasks submit and rerun), and the stop of a download
/// run (`DownloadOpts::stop`).
///
/// When any task receives a 429, all concurrent tasks pause until the wait
/// period expires ([`RateLimiter::retry`]). When any task receives a 429
/// whose `Retry-After` is above the 429 rule's cap, the whole batch stops
/// ([`RateLimiter::stop`]): no task sends another request.
#[derive(Clone, Debug)]
pub struct RateLimiter {
    paused: Arc<AtomicBool>,
    notify: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    /// The `Retry-After` that stopped the batch, in seconds.
    stop_retry_after: Arc<AtomicU64>,
    stop_notify: Arc<Notify>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
            stopped: Arc::new(AtomicBool::new(false)),
            stop_retry_after: Arc::new(AtomicU64::new(0)),
            stop_notify: Arc::new(Notify::new()),
        }
    }

    /// Check if we're rate-limited. If so, wait until resumed, or until the
    /// batch is stopped.
    pub async fn wait_if_paused(&self) {
        loop {
            // Create the Notified future *before* checking the flag, so a
            // notify_waiters() that fires between the check and the await
            // is still observed. Checking first loses that wake-up and
            // deadlocks the waiter (TOCTOU race).
            let notified = self.notify.notified();
            if !self.paused.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Stop the batch: the server answered a 429 with a `Retry-After` of
    /// `retry_after` seconds, more than the 429 rule waits. Every task
    /// waiting in a pause or a retry wait wakes, and no task sends another
    /// request through [`RateLimiter::retry`] or [`retry_in_batch`]. The
    /// first stop's value is kept.
    pub fn stop(&self, retry_after: u64) {
        if self
            .stopped
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.stop_retry_after.store(retry_after, Ordering::SeqCst);
        }
        self.notify.notify_waiters();
        self.stop_notify.notify_waiters();
    }

    /// The `Retry-After` (seconds) that stopped the batch, or `None` while
    /// it runs.
    pub fn stopped(&self) -> Option<u64> {
        self.stopped
            .load(Ordering::SeqCst)
            .then(|| self.stop_retry_after.load(Ordering::SeqCst))
    }

    /// Wait until the batch is stopped; at once if it is already.
    pub async fn wait_stopped(&self) {
        loop {
            let stopped = self.stop_notify.notified();
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            stopped.await;
        }
    }

    /// Sleep `wait`, or less if the batch is stopped meanwhile.
    pub async fn sleep_unless_stopped(&self, wait: Duration) {
        let stopped = self.stop_notify.notified();
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = stopped => {}
        }
    }

    /// Signal that a 429 was received. Pauses all tasks for the
    /// specified duration, then resumes. Only the first task to
    /// call this triggers the actual wait — other callers just
    /// wait for the pause to end. A stop ends the pause early.
    ///
    /// The `on_pause` callback is invoked with the pause duration
    /// (in seconds) when this task wins the pause race, allowing
    /// the caller to display a status message before the sleep begins.
    pub async fn pause_for(&self, seconds: u64, on_pause: impl FnOnce(u64)) {
        // Only one task should trigger the pause
        if self
            .paused
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            on_pause(seconds);
            self.sleep_unless_stopped(Duration::from_secs(seconds))
                .await;
            self.paused.store(false, Ordering::SeqCst);
            self.notify.notify_waiters();
        } else {
            // Another task already triggered a pause — just wait
            self.wait_if_paused().await;
        }
    }

    /// The decision after a 429 in a batch: `Ok(wait)` to resend after
    /// `wait`, `Err(error)` to give this item up. A `Retry-After` above the
    /// cap also stops the batch.
    fn after_429(
        &self,
        rule: &RateLimitRetry,
        retry_after: u64,
        n_past_retries: u32,
    ) -> std::result::Result<Duration, IaError> {
        if is_over_rate_limit_cap(retry_after) {
            tracing::warn!(
                retry_after_s = retry_after,
                "server asked for a Retry-After above the 429 cap; stopping the batch"
            );
            self.stop(retry_after);
            return Err(IaError::RateLimited { retry_after });
        }
        rule.next_wait(retry_after, n_past_retries)
            .ok_or(IaError::RateLimited { retry_after })
    }

    /// Run `request` until it ends in something other than
    /// [`IaError::RateLimited`], pausing every task that shares this limiter
    /// for each `429`'s wait under `rule` (see
    /// [`crate::retry::RateLimitRetry`]), then sending the request again.
    /// `on_pause` is called with the pause in whole seconds when this task
    /// starts it. Past the rule's budget the last `RateLimited` is returned.
    ///
    /// `None` when the batch is stopped before this request is (re)sent;
    /// the caller records nothing for it, so a rerun picks it up. A 429
    /// whose `Retry-After` is above the rule's cap stops the batch and
    /// returns that `RateLimited` for this request.
    pub async fn retry<T, F, Fut>(
        &self,
        rule: RateLimitRetry,
        mut request: F,
        mut on_pause: impl FnMut(u64),
    ) -> Option<Result<T>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut n_past_retries: u32 = 0;
        loop {
            self.wait_if_paused().await;
            if self.stopped().is_some() {
                return None;
            }
            match request().await {
                Err(IaError::RateLimited { retry_after }) => {
                    let wait = match self.after_429(&rule, retry_after, n_past_retries) {
                        Ok(wait) => wait,
                        Err(e) => return Some(Err(e)),
                    };
                    n_past_retries += 1;
                    // A task whose 429 arrives during another task's pause
                    // only waits out the rest of that pause in `pause_for`;
                    // it still waits its own `wait` from its own 429, so no
                    // task resends sooner than the rule allows.
                    let own_deadline = tokio::time::Instant::now() + wait;
                    self.pause_for(whole_secs_up(wait), &mut on_pause).await;
                    self.sleep_unless_stopped(
                        own_deadline.saturating_duration_since(tokio::time::Instant::now()),
                    )
                    .await;
                }
                other => return Some(other),
            }
        }
    }

    /// Whether we're currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

/// Run one item's `request` in a batch whose workers retry on their own
/// (no shared pause): resend a 429 under `rule`, waiting that item's wait,
/// and stop the whole `batch` on a `Retry-After` above the rule's cap, as
/// [`RateLimiter::retry`] does. `on_wait` is called before each resend with
/// the wait and the resend's number. `None` when the batch is stopped
/// before this request is (re)sent.
pub async fn retry_in_batch<T, F, Fut>(
    batch: &RateLimiter,
    rule: RateLimitRetry,
    mut request: F,
    mut on_wait: impl FnMut(Duration, u32),
) -> Option<Result<T>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut n_past_retries: u32 = 0;
    loop {
        if batch.stopped().is_some() {
            return None;
        }
        match request().await {
            Err(IaError::RateLimited { retry_after }) => {
                let wait = match batch.after_429(&rule, retry_after, n_past_retries) {
                    Ok(wait) => wait,
                    Err(e) => return Some(Err(e)),
                };
                n_past_retries += 1;
                on_wait(wait, n_past_retries);
                batch.sleep_unless_stopped(wait).await;
            }
            other => return Some(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Retry-After: 0` pauses for the 1 s floor, and the budget ends the
    /// retries with the last `RateLimited`.
    #[tokio::test(start_paused = true)]
    async fn retry_floors_zero_and_stops_at_the_budget() {
        let rl = RateLimiter::new();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let mut pauses = Vec::new();
        let start = tokio::time::Instant::now();
        let result: Option<Result<()>> = rl
            .retry(
                RateLimitRetry::new(2),
                || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Err(IaError::RateLimited { retry_after: 0 }) }
                },
                |secs| pauses.push(secs),
            )
            .await;
        assert!(matches!(
            result,
            Some(Err(IaError::RateLimited { retry_after: 0 }))
        ));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "first attempt and two resends"
        );
        assert_eq!(rl.stopped(), None, "a spent budget does not stop the batch");
        assert_eq!(pauses.len(), 2);
        assert!(pauses.iter().all(|&s| s >= 1), "{pauses:?}");
        assert!(start.elapsed() >= std::time::Duration::from_secs(2));
    }

    /// A `Retry-After` above the cap is not waited: the error comes back at
    /// once with the server's value, the batch is stopped, and a later
    /// request through the limiter is not sent.
    #[tokio::test(start_paused = true)]
    async fn retry_does_not_wait_a_retry_after_above_the_cap() {
        let rl = RateLimiter::new();
        let start = tokio::time::Instant::now();
        let result: Option<Result<()>> = rl
            .retry(
                RateLimitRetry::new(10),
                || async { Err(IaError::RateLimited { retry_after: 3600 }) },
                |_| {},
            )
            .await;
        assert!(matches!(
            result,
            Some(Err(IaError::RateLimited { retry_after: 3600 }))
        ));
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(rl.stopped(), Some(3600));

        let sent = std::sync::atomic::AtomicBool::new(false);
        let next: Option<Result<()>> = rl
            .retry(
                RateLimitRetry::new(10),
                || {
                    sent.store(true, Ordering::SeqCst);
                    async { Ok(()) }
                },
                |_| {},
            )
            .await;
        assert!(next.is_none());
        assert!(
            !sent.load(Ordering::SeqCst),
            "a stopped batch sends nothing"
        );
    }

    /// `wait_stopped` wakes when the batch is stopped, and returns at
    /// once when it already is.
    #[tokio::test]
    async fn wait_stopped_returns_once_stopped() {
        let rl = RateLimiter::new();
        let waiter = tokio::spawn({
            let rl = rl.clone();
            async move { rl.wait_stopped().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        rl.stop(3601);
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("wait_stopped did not wake on the stop")
            .unwrap();
        rl.wait_stopped().await;
    }

    /// A stop wakes a task in its own retry wait at once, and it does not
    /// send again.
    #[tokio::test(start_paused = true)]
    async fn stop_ends_waits_and_sends_nothing_more() {
        let rl = RateLimiter::new();
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (rl2, calls2) = (rl.clone(), calls.clone());
        let waiter = tokio::spawn(async move {
            retry_in_batch(
                &rl2,
                RateLimitRetry::new(10),
                || {
                    calls2.fetch_add(1, Ordering::SeqCst);
                    async { Err::<(), _>(IaError::RateLimited { retry_after: 300 }) }
                },
                |_, _| {},
            )
            .await
        });
        tokio::time::sleep(Duration::from_secs(10)).await;
        let start = tokio::time::Instant::now();
        rl.stop(3600);
        let result = waiter.await.unwrap();
        assert!(result.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// A task whose 429 arrives while another task's pause is nearly over
    /// still waits its own wait (here the 1 s floor) from its own 429.
    #[tokio::test(start_paused = true)]
    async fn retry_joining_a_pause_still_waits_its_own_wait() {
        let rl = RateLimiter::new();
        let rl2 = rl.clone();
        // Another task pauses everyone for 1 s.
        let pauser = tokio::spawn(async move { rl2.pause_for(1, |_| {}).await });
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        // This task's request was in flight; its 429 comes at 0.9 s, while
        // the limiter is still paused.
        let calls = std::sync::atomic::AtomicU32::new(0);
        let mut first_429_at = None;
        let mut resent_at = None;
        let result = rl
            .retry(
                RateLimitRetry::new(3),
                || {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        first_429_at = Some(tokio::time::Instant::now());
                    } else {
                        resent_at = Some(tokio::time::Instant::now());
                    }
                    async move {
                        if n == 0 {
                            Err(IaError::RateLimited { retry_after: 0 })
                        } else {
                            Ok(())
                        }
                    }
                },
                |_| {},
            )
            .await;
        pauser.await.unwrap();
        assert!(matches!(result, Some(Ok(()))));
        let gap = resent_at.unwrap() - first_429_at.unwrap();
        assert!(
            gap >= crate::retry::RATE_LIMIT_MIN_WAIT,
            "resent {gap:?} after its own 429"
        );
    }

    /// A success after a 429 is returned after one pause of the header's
    /// length.
    #[tokio::test(start_paused = true)]
    async fn retry_waits_the_retry_after_then_succeeds() {
        let rl = RateLimiter::new();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let start = tokio::time::Instant::now();
        let result = rl
            .retry(
                RateLimitRetry::new(10),
                || {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n == 0 {
                            Err(IaError::RateLimited { retry_after: 5 })
                        } else {
                            Ok(n)
                        }
                    }
                },
                |_| {},
            )
            .await;
        assert_eq!(result.and_then(|r| r.ok()), Some(1));
        assert!(start.elapsed() >= std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn not_paused_by_default() {
        let rl = RateLimiter::new();
        assert!(!rl.is_paused());
        // wait_if_paused should return immediately when not paused
        rl.wait_if_paused().await;
    }

    #[tokio::test]
    async fn pause_and_resume() {
        let rl = RateLimiter::new();
        let rl2 = rl.clone();

        let handle = tokio::spawn(async move {
            rl2.pause_for(1, |_| {}).await;
        });

        // Give it a moment to start the pause
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(rl.is_paused());

        handle.await.unwrap();
        assert!(!rl.is_paused());
    }

    #[tokio::test]
    async fn pause_for_invokes_on_pause_callback() {
        let rl = RateLimiter::new();
        let (tx, rx) = tokio::sync::oneshot::channel();

        let rl2 = rl.clone();
        let handle = tokio::spawn(async move {
            rl2.pause_for(1, |secs| {
                let _ = tx.send(secs);
            })
            .await;
        });

        let reported_secs = rx.await.unwrap();
        assert_eq!(reported_secs, 1);

        handle.await.unwrap();
    }

    #[tokio::test]
    async fn wait_if_paused_blocks_until_resume() {
        let rl = RateLimiter::new();
        let rl_pauser = rl.clone();
        let rl_waiter = rl.clone();

        // Start a short pause
        let pause_handle = tokio::spawn(async move {
            rl_pauser.pause_for(1, |_| {}).await;
        });

        // Give it a moment to start the pause
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(rl.is_paused());

        // Another task waits for the pause to end
        let wait_handle = tokio::spawn(async move {
            rl_waiter.wait_if_paused().await;
        });

        // Both should complete after the pause duration
        pause_handle.await.unwrap();
        wait_handle.await.unwrap();
        assert!(!rl.is_paused());
    }

    #[tokio::test]
    async fn multiple_pause_calls_only_one_triggers() {
        let rl = RateLimiter::new();
        let rl1 = rl.clone();
        let rl2 = rl.clone();

        let start = std::time::Instant::now();

        // Two tasks try to pause simultaneously
        let h1 = tokio::spawn(async move {
            rl1.pause_for(1, |_| {}).await;
        });
        let h2 = tokio::spawn(async move {
            // Small delay so first task wins the compare_exchange
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            rl2.pause_for(1, |_| {}).await;
        });

        h1.await.unwrap();
        h2.await.unwrap();

        let elapsed = start.elapsed();
        // Should complete in ~1 second, not ~2 (only one pause)
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "took {elapsed:?}, expected ~1s"
        );
        assert!(!rl.is_paused());
    }

    /// Regression test for a lost-wakeup (TOCTOU) race: if resume fires
    /// between the waiter's `paused` check and its `Notified` registration,
    /// the waiter must not block forever. Runs many iterations on a
    /// multi-threaded runtime to give the race window real parallelism.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn resume_racing_with_wait_does_not_lose_wakeup() {
        for i in 0..50_000u32 {
            let rl = RateLimiter::new();
            rl.paused.store(true, Ordering::SeqCst);

            let rl_waiter = rl.clone();
            let waiter = tokio::spawn(async move {
                rl_waiter.wait_if_paused().await;
            });

            // Resume from this thread — races with the waiter's
            // load/registration on another worker thread. The spin sweep
            // varies the timing offset so the store+notify lands at
            // different points within the waiter's execution.
            for _ in 0..(i % 2000) {
                std::hint::spin_loop();
            }
            rl.paused.store(false, Ordering::SeqCst);
            rl.notify.notify_waiters();

            tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
                .await
                .unwrap_or_else(|_| panic!("waiter deadlocked on iteration {i}: wake-up lost"))
                .unwrap();
        }
    }

    #[tokio::test]
    async fn is_paused_reflects_state() {
        let rl = RateLimiter::new();
        assert!(!rl.is_paused());

        let rl2 = rl.clone();
        let handle = tokio::spawn(async move {
            rl2.pause_for(1, |_| {}).await;
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(rl.is_paused());

        handle.await.unwrap();
        assert!(!rl.is_paused());
    }
}
