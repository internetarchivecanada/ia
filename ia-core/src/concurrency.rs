//! Adaptive concurrency limiter using AIMD (Additive Increase, Multiplicative Decrease).
//!
//! Provides [`AdaptiveLimiter`], a concurrency gate that automatically adjusts
//! the number of in-flight operations based on server feedback (429 responses).
//! Designed for reuse across any batch operation — metadata export, download, writes.
//!
//! # Modes
//!
//! - **Adaptive** ([`AdaptiveLimiter::new`]): starts at `initial` concurrency,
//!   ramps up on sustained success, backs off on 429.
//! - **Fixed** ([`AdaptiveLimiter::fixed`]): holds concurrency constant,
//!   still pauses all workers on 429.
//!
//! # Algorithm
//!
//! Same principle as TCP congestion control:
//! - **Additive increase**: after `target` consecutive successes, increment
//!   concurrency by 1 (up to `ceiling`).
//! - **Multiplicative decrease**: on 429, halve concurrency (down to `floor`)
//!   and pause all workers for the server's `Retry-After` duration.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

use crate::error::{IaError, Result};
use crate::rate_limit::RateLimiter;

/// Adaptive concurrency limiter.
///
/// Clone is cheap (inner state is `Arc`-shared).
#[derive(Clone)]
pub struct AdaptiveLimiter {
    inner: Arc<Inner>,
}

struct Inner {
    /// Current concurrency target (the "window").
    target: AtomicUsize,
    /// Number of permits currently held by workers.
    active: AtomicUsize,
    /// Minimum concurrency — never goes below this.
    floor: usize,
    /// Maximum concurrency — never goes above this.
    ceiling: usize,
    /// Whether AIMD adjustment is enabled.
    adaptive: bool,
    /// Global pause on 429 — shared across all workers.
    rate_limiter: RateLimiter,
    /// Wakes waiters when a permit is released or target increases.
    notify: Notify,
    /// Successes since last concurrency increase.
    successes_since_increase: AtomicUsize,
    /// Incremented on every backoff; lets `on_success` detect stale counts.
    backoff_generation: AtomicUsize,
}

impl std::fmt::Debug for AdaptiveLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdaptiveLimiter")
            .field("target", &self.inner.target.load(Ordering::Relaxed))
            .field("active", &self.inner.active.load(Ordering::Relaxed))
            .field("floor", &self.inner.floor)
            .field("ceiling", &self.inner.ceiling)
            .field("adaptive", &self.inner.adaptive)
            .finish()
    }
}

/// RAII permit returned by [`AdaptiveLimiter::acquire`].
///
/// Decrements the active count and notifies waiters on drop. It wakes every
/// waiter, not one: a waiter woken alone could be a cancelled `acquire`
/// whose future is dropped before it runs, and the wake-up would be lost.
/// Woken waiters re-check the counts and all but those that fit wait again.
pub struct AdaptivePermit {
    inner: Arc<Inner>,
}

impl Drop for AdaptivePermit {
    fn drop(&mut self) {
        self.inner.active.fetch_sub(1, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }
}

impl AdaptiveLimiter {
    /// Create an adaptive limiter that adjusts concurrency via AIMD.
    ///
    /// - `initial`: starting concurrency
    /// - `floor`: minimum concurrency (never drops below this on backoff)
    /// - `ceiling`: maximum concurrency (never exceeds this on ramp-up)
    ///
    /// # Errors
    ///
    /// Returns [`IaError::InvalidArgument`] if `floor == 0`,
    /// `initial < floor`, or `initial > ceiling`.
    pub fn new(initial: usize, floor: usize, ceiling: usize) -> Result<Self> {
        if floor == 0 {
            return Err(IaError::InvalidArgument(
                "concurrency floor must be > 0".into(),
            ));
        }
        if initial < floor {
            return Err(IaError::InvalidArgument(format!(
                "initial concurrency ({initial}) must be >= floor ({floor})"
            )));
        }
        if initial > ceiling {
            return Err(IaError::InvalidArgument(format!(
                "initial concurrency ({initial}) must be <= ceiling ({ceiling})"
            )));
        }

        Ok(Self {
            inner: Arc::new(Inner {
                target: AtomicUsize::new(initial),
                active: AtomicUsize::new(0),
                floor,
                ceiling,
                adaptive: true,
                rate_limiter: RateLimiter::new(),
                notify: Notify::new(),
                successes_since_increase: AtomicUsize::new(0),
                backoff_generation: AtomicUsize::new(0),
            }),
        })
    }

    /// Create a fixed-concurrency limiter (no AIMD adjustment).
    ///
    /// Still pauses all workers on 429 via [`on_rate_limited`](Self::on_rate_limited).
    ///
    /// # Errors
    ///
    /// Returns [`IaError::InvalidArgument`] if `n == 0`.
    pub fn fixed(n: usize) -> Result<Self> {
        if n == 0 {
            return Err(IaError::InvalidArgument(
                "fixed concurrency must be greater than 0".into(),
            ));
        }

        Ok(Self {
            inner: Arc::new(Inner {
                target: AtomicUsize::new(n),
                active: AtomicUsize::new(0),
                floor: n,
                ceiling: n,
                adaptive: false,
                rate_limiter: RateLimiter::new(),
                notify: Notify::new(),
                successes_since_increase: AtomicUsize::new(0),
                backoff_generation: AtomicUsize::new(0),
            }),
        })
    }

    /// Acquire a concurrency permit.
    ///
    /// Blocks until `active < target` and not paused by a 429. Returns an
    /// RAII [`AdaptivePermit`] that releases the slot on drop.
    pub async fn acquire(&self) -> AdaptivePermit {
        loop {
            // Respect global 429 pause before trying to acquire.
            self.inner.rate_limiter.wait_if_paused().await;

            // Register for wake-ups before reading the counts. A release
            // or target increase calls `notify_waiters`, which wakes only
            // `Notified` futures that already exist and stores nothing for
            // later; one that lands after the counts are read and before
            // the future exists would be missed, leaving this task asleep
            // with a slot free. `enable` adds the future to the waiter
            // list now rather than at its first poll.
            let mut notified = std::pin::pin!(self.inner.notify.notified());
            notified.as_mut().enable();

            let active = self.inner.active.load(Ordering::SeqCst);
            let target = self.inner.target.load(Ordering::SeqCst);

            if active < target {
                // Try to claim a slot via CAS.
                if self
                    .inner
                    .active
                    .compare_exchange(active, active + 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return AdaptivePermit {
                        inner: Arc::clone(&self.inner),
                    };
                }
                // CAS failed — another task grabbed the slot, retry immediately.
            } else {
                // Test-only: run what a test placed here, between the
                // capacity check and the wait.
                #[cfg(test)]
                tests::before_wait();
                // At capacity — wait for a release or target increase
                // signalled at any point since `notified` was created.
                notified.await;
            }
        }
    }

    /// Record a successful request.
    ///
    /// In adaptive mode, increments the success counter. After `target`
    /// consecutive successes, increases concurrency by 1 (up to ceiling).
    /// No-op in fixed mode.
    pub fn on_success(&self) {
        if !self.inner.adaptive {
            return;
        }

        let gen = self.inner.backoff_generation.load(Ordering::SeqCst);
        let count = self
            .inner
            .successes_since_increase
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        let target = self.inner.target.load(Ordering::SeqCst);

        // After `target` successes, try to bump concurrency by 1.
        // CAS on the counter ensures only one thread wins the reset.
        if count >= target && target < self.inner.ceiling {
            // A backoff between our fetch_add and this check invalidated
            // our count — the counter was already reset to 0.
            if self.inner.backoff_generation.load(Ordering::SeqCst) != gen {
                return;
            }
            if self
                .inner
                .successes_since_increase
                .compare_exchange(count, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                // Another thread already reset — they'll handle the bump.
                return;
            }

            // CAS loop to increment target by 1, respecting ceiling.
            loop {
                let current = self.inner.target.load(Ordering::SeqCst);
                if current >= self.inner.ceiling {
                    break;
                }
                if self
                    .inner
                    .target
                    .compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    // Wake all waiters; each re-checks the counts and one
                    // takes the new slot.
                    self.inner.notify.notify_waiters();
                    break;
                }
            }
        }
    }

    /// Record a 429 rate-limit response.
    ///
    /// In adaptive mode, halves the concurrency target (respecting floor).
    /// In both modes, pauses all workers for `retry_after` seconds.
    ///
    /// The `on_pause` callback fires when this task wins the pause race
    /// (only one task actually sleeps; others just wait). Use it for
    /// status messages.
    pub async fn on_rate_limited(
        &self,
        retry_after: u64,
        on_pause: impl FnOnce(usize, usize, u64),
    ) {
        let old_target = self.inner.target.load(Ordering::SeqCst);

        if self.inner.adaptive {
            // Multiplicative decrease: halve target, respecting floor.
            loop {
                let current = self.inner.target.load(Ordering::SeqCst);
                let new_target = (current / 2).max(self.inner.floor);
                if new_target == current {
                    break;
                }
                if self
                    .inner
                    .target
                    .compare_exchange(current, new_target, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    // No wake-up: a lower target frees no slot. Waiters
                    // are admitted by later releases, which wake them.
                    // Reset success counter and bump generation so stale
                    // on_success calls don't undo the backoff.
                    self.inner
                        .successes_since_increase
                        .store(0, Ordering::SeqCst);
                    self.inner.backoff_generation.fetch_add(1, Ordering::SeqCst);
                    break;
                }
            }
        }

        let new_target = self.inner.target.load(Ordering::SeqCst);
        self.inner
            .rate_limiter
            .pause_for(retry_after, |secs| {
                on_pause(old_target, new_target, secs);
            })
            .await;
    }

    /// Current concurrency target.
    pub fn target(&self) -> usize {
        self.inner.target.load(Ordering::SeqCst)
    }

    /// Stop the batch: see [`RateLimiter::stop`]. A task waiting in a pause
    /// wakes; callers check [`AdaptiveLimiter::stopped`] before each request.
    pub fn stop(&self, retry_after: u64) {
        self.inner.rate_limiter.stop(retry_after);
    }

    /// The `Retry-After` that stopped the batch, or `None` while it runs.
    pub fn stopped(&self) -> Option<u64> {
        self.inner.rate_limiter.stopped()
    }

    /// Sleep `wait`, or less if the batch is stopped meanwhile.
    pub async fn sleep_unless_stopped(&self, wait: std::time::Duration) {
        self.inner.rate_limiter.sleep_unless_stopped(wait).await;
    }

    /// Whether this limiter uses adaptive AIMD.
    pub fn is_adaptive(&self) -> bool {
        self.inner.adaptive
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn acquire_respects_target() {
        let lim = AdaptiveLimiter::fixed(2).unwrap();

        let _p1 = lim.acquire().await;
        let _p2 = lim.acquire().await;

        // Third acquire should not complete immediately.
        let result = tokio::time::timeout(Duration::from_millis(50), lim.acquire()).await;
        assert!(result.is_err(), "should have timed out at capacity");
    }

    #[tokio::test]
    async fn permit_drop_releases_slot() {
        let lim = AdaptiveLimiter::fixed(1).unwrap();

        let p = lim.acquire().await;
        drop(p);

        // Should be able to acquire again immediately.
        let result = tokio::time::timeout(Duration::from_millis(50), lim.acquire()).await;
        assert!(result.is_ok(), "should acquire after permit dropped");
    }

    #[tokio::test]
    async fn on_success_increases_target() {
        let lim = AdaptiveLimiter::new(2, 2, 100).unwrap();
        assert_eq!(lim.target(), 2);

        // Need `target` (2) successes to bump by 1.
        lim.on_success();
        assert_eq!(lim.target(), 2); // not yet
        lim.on_success();
        assert_eq!(lim.target(), 3); // bumped!

        // Now need 3 successes for next bump.
        lim.on_success();
        lim.on_success();
        assert_eq!(lim.target(), 3); // not yet
        lim.on_success();
        assert_eq!(lim.target(), 4); // bumped!
    }

    #[tokio::test]
    async fn on_rate_limited_halves_target() {
        let lim = AdaptiveLimiter::new(20, 2, 200).unwrap();
        assert_eq!(lim.target(), 20);

        lim.on_rate_limited(0, |_, _, _| {}).await;
        assert_eq!(lim.target(), 10);

        lim.on_rate_limited(0, |_, _, _| {}).await;
        assert_eq!(lim.target(), 5);

        lim.on_rate_limited(0, |_, _, _| {}).await;
        assert_eq!(lim.target(), 2); // floor is 2, 5/2=2

        lim.on_rate_limited(0, |_, _, _| {}).await;
        assert_eq!(lim.target(), 2); // stays at floor
    }

    #[tokio::test]
    async fn fixed_mode_no_aimd() {
        let lim = AdaptiveLimiter::fixed(10).unwrap();
        assert_eq!(lim.target(), 10);
        assert!(!lim.is_adaptive());

        // Successes should not change target.
        for _ in 0..100 {
            lim.on_success();
        }
        assert_eq!(lim.target(), 10);

        // Rate limit should not change target (but still pauses).
        lim.on_rate_limited(0, |_, _, _| {}).await;
        assert_eq!(lim.target(), 10);
    }

    #[tokio::test]
    async fn ceiling_respected() {
        let lim = AdaptiveLimiter::new(3, 2, 4).unwrap();
        assert_eq!(lim.target(), 3);

        // 3 successes → bump to 4
        for _ in 0..3 {
            lim.on_success();
        }
        assert_eq!(lim.target(), 4);

        // 4 more successes → should NOT exceed ceiling of 4
        for _ in 0..4 {
            lim.on_success();
        }
        assert_eq!(lim.target(), 4);
    }

    #[tokio::test]
    async fn on_rate_limited_pauses_all() {
        let lim = AdaptiveLimiter::new(10, 2, 200).unwrap();

        // Start a 1-second pause.
        let lim2 = lim.clone();
        let pause_handle = tokio::spawn(async move {
            lim2.on_rate_limited(1, |_, _, _| {}).await;
        });

        // Give it time to enter the pause.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Acquire should block during the pause.
        let lim3 = lim.clone();
        let acquire_result = tokio::time::timeout(Duration::from_millis(200), lim3.acquire()).await;
        assert!(acquire_result.is_err(), "acquire should block while paused");

        // Wait for pause to end.
        pause_handle.await.unwrap();

        // Now acquire should succeed.
        let acquire_result = tokio::time::timeout(Duration::from_millis(200), lim.acquire()).await;
        assert!(
            acquire_result.is_ok(),
            "acquire should succeed after pause ends"
        );
    }

    #[tokio::test]
    async fn concurrent_acquire_release() {
        let lim = AdaptiveLimiter::fixed(5).unwrap();
        let mut handles = Vec::new();

        for _ in 0..20 {
            let lim = lim.clone();
            handles.push(tokio::spawn(async move {
                let _permit = lim.acquire().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }));
        }

        // All 20 tasks should complete (5 at a time).
        let result =
            tokio::time::timeout(Duration::from_secs(2), futures::future::join_all(handles)).await;
        assert!(result.is_ok(), "all tasks should complete");
    }

    #[test]
    fn zero_floor_is_error() {
        let err = AdaptiveLimiter::new(1, 0, 10).expect_err("floor 0 must be rejected");
        assert!(err.to_string().contains("floor"), "got: {err}");
    }

    #[test]
    fn initial_below_floor_is_error() {
        assert!(AdaptiveLimiter::new(1, 5, 10).is_err());
    }

    #[test]
    fn initial_above_ceiling_is_error() {
        assert!(AdaptiveLimiter::new(20, 2, 10).is_err());
    }

    #[test]
    fn fixed_zero_is_error() {
        let err = AdaptiveLimiter::fixed(0).expect_err("concurrency 0 must be rejected");
        assert!(err.to_string().contains("greater than 0"), "got: {err}");
    }

    #[test]
    fn valid_bounds_are_ok() {
        assert!(AdaptiveLimiter::new(10, 2, 200).is_ok());
        assert!(AdaptiveLimiter::new(2, 2, 2).is_ok());
        assert!(AdaptiveLimiter::fixed(1).is_ok());
    }

    #[tokio::test]
    async fn on_success_after_backoff_does_not_bump() {
        let lim = AdaptiveLimiter::new(10, 2, 100).unwrap();
        assert_eq!(lim.target(), 10);

        // 9 successes — one short of the threshold.
        for _ in 0..9 {
            lim.on_success();
        }
        assert_eq!(lim.target(), 10);

        // Backoff: halves target to 5, resets counter, bumps generation.
        lim.on_rate_limited(0, |_, _, _| {}).await;
        assert_eq!(lim.target(), 5);

        // The "stale 10th" success — should NOT bump target.
        lim.on_success();
        assert_eq!(lim.target(), 5, "stale success must not undo backoff");
    }

    #[tokio::test]
    async fn drain_after_backoff() {
        // After backoff halves target, re-acquiring should respect the new limit.
        let lim = AdaptiveLimiter::new(10, 2, 100).unwrap();

        // Backoff: halves target to 5.
        lim.on_rate_limited(0, |_, _, _| {}).await;
        assert_eq!(lim.target(), 5);

        // Acquire 5 permits — should all succeed.
        let mut permits = Vec::new();
        for _ in 0..5 {
            let p = tokio::time::timeout(Duration::from_millis(50), lim.acquire()).await;
            assert!(p.is_ok(), "should acquire within new target");
            permits.push(p.unwrap());
        }

        // 6th acquire should block (active=5, target=5).
        let blocked = tokio::time::timeout(Duration::from_millis(50), lim.acquire()).await;
        assert!(blocked.is_err(), "should block at capacity after backoff");
    }

    // -- review sweep 2026-11-30: a release between the check and the wait --

    thread_local! {
        static BEFORE_WAIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Called by `acquire` after it found no free slot and before it waits.
    /// Runs, once, what the test on this thread placed in [`BEFORE_WAIT`].
    pub(super) fn before_wait() {
        if let Some(f) = BEFORE_WAIT.with(|slot| slot.borrow_mut().take()) {
            f();
        }
    }

    /// The only permit is released after `acquire` has seen the limiter
    /// full and before it starts waiting. `notify_waiters` wakes only those
    /// already waiting, so the release is missed and `acquire` waits for a
    /// release that never comes, with the slot free.
    #[tokio::test]
    async fn a_release_between_the_check_and_the_wait_is_not_missed() {
        let lim = AdaptiveLimiter::fixed(1).unwrap();
        let held = lim.acquire().await;
        BEFORE_WAIT.with(|slot| *slot.borrow_mut() = Some(Box::new(move || drop(held))));

        let got = tokio::time::timeout(Duration::from_secs(2), lim.acquire()).await;

        let active = lim.inner.active.load(Ordering::SeqCst);
        let target = lim.inner.target.load(Ordering::SeqCst);
        assert!(
            got.is_ok(),
            "acquire still waiting after 2 s with the slot free (active {active}, target {target})"
        );
    }

    /// The target is raised after `acquire` has seen the limiter full and
    /// before it starts waiting. The wake-up from the increase must not be
    /// missed: the new slot is free and `acquire` must take it.
    #[tokio::test]
    async fn a_target_increase_between_the_check_and_the_wait_is_not_missed() {
        // initial 1, floor 1, ceiling 4: one success raises the target to 2.
        let lim = AdaptiveLimiter::new(1, 1, 4).unwrap();
        let _held = lim.acquire().await;
        let raiser = lim.clone();
        BEFORE_WAIT.with(|slot| *slot.borrow_mut() = Some(Box::new(move || raiser.on_success())));

        let got = tokio::time::timeout(Duration::from_secs(2), lim.acquire()).await;

        assert_eq!(lim.target(), 2, "the hook did not raise the target");
        assert!(
            got.is_ok(),
            "acquire still waiting after 2 s with a slot free (active {}, target 2)",
            lim.inner.active.load(Ordering::SeqCst)
        );
    }

    /// Spawn a task that acquires a permit, counts it in `got`, and holds
    /// it until the task is aborted.
    fn spawn_holder(lim: &AdaptiveLimiter, got: &Arc<AtomicUsize>) -> tokio::task::JoinHandle<()> {
        let lim = lim.clone();
        let got = Arc::clone(got);
        tokio::spawn(async move {
            let _permit = lim.acquire().await;
            got.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        })
    }

    /// Let spawned tasks on this current-thread runtime run until they
    /// block.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// A waiting `acquire` whose future is dropped takes no slot, and the
    /// remaining waiter still gets the free one, whether the drop comes
    /// before or after the release. Guards the choice of `notify_waiters`:
    /// with `notify_one` the single wake-up could go to the dropped waiter.
    #[tokio::test]
    async fn a_cancelled_waiter_does_not_strand_the_slot() {
        for release_first in [false, true] {
            let lim = AdaptiveLimiter::fixed(1).unwrap();
            let held = lim.acquire().await;

            let mut a = Box::pin(lim.acquire());
            let mut b = Box::pin(lim.acquire());
            // Poll both once so each is queued as a waiter.
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut a)
                .await
                .is_err());
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut b)
                .await
                .is_err());

            if release_first {
                drop(held);
                drop(a);
            } else {
                drop(a);
                drop(held);
            }
            assert_eq!(lim.inner.active.load(Ordering::SeqCst), 0);

            let got = tokio::time::timeout(Duration::from_secs(2), b).await;
            assert!(
                got.is_ok(),
                "release_first {release_first}: the remaining waiter never got the free slot"
            );
        }
    }

    /// Raising the target by one with three tasks waiting lets exactly one
    /// of them through; raising it again lets one more through.
    #[tokio::test]
    async fn a_target_increase_admits_one_waiter_per_new_slot() {
        // initial 2, floor 2, ceiling 10: two successes raise the target to 3,
        // three more raise it to 4.
        let lim = AdaptiveLimiter::new(2, 2, 10).unwrap();
        let _p1 = lim.acquire().await;
        let _p2 = lim.acquire().await;
        let got = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..3).map(|_| spawn_holder(&lim, &got)).collect();
        settle().await;
        assert_eq!(got.load(Ordering::SeqCst), 0, "a waiter got in at capacity");

        lim.on_success();
        lim.on_success();
        assert_eq!(lim.target(), 3);
        settle().await;
        assert_eq!(
            got.load(Ordering::SeqCst),
            1,
            "target 2 -> 3 must admit one waiter"
        );

        for _ in 0..3 {
            lim.on_success();
        }
        assert_eq!(lim.target(), 4);
        settle().await;
        assert_eq!(
            got.load(Ordering::SeqCst),
            2,
            "target 3 -> 4 must admit one more"
        );
        assert_eq!(lim.inner.active.load(Ordering::SeqCst), 4);

        for t in tasks {
            t.abort();
        }
    }

    /// After the target is halved, releases admit a waiter only once
    /// `active` is below the new target, and then they do admit it.
    #[tokio::test]
    async fn a_target_decrease_admits_waiters_only_below_the_new_target() {
        // initial 4, floor 1: one 429 halves the target to 2.
        let lim = AdaptiveLimiter::new(4, 1, 10).unwrap();
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(lim.acquire().await);
        }
        let got = Arc::new(AtomicUsize::new(0));
        let waiter = spawn_holder(&lim, &got);
        settle().await;

        lim.on_rate_limited(0, |_, _, _| {}).await;
        assert_eq!(lim.target(), 2);

        // 4 -> 2 held: active == target, the waiter must still wait.
        held.pop();
        held.pop();
        settle().await;
        assert_eq!(
            got.load(Ordering::SeqCst),
            0,
            "admitted at active == target"
        );

        // 2 -> 1 held: a slot is free under the new target.
        held.pop();
        settle().await;
        assert_eq!(
            got.load(Ordering::SeqCst),
            1,
            "waiter not admitted below the new target"
        );
        assert_eq!(lim.inner.active.load(Ordering::SeqCst), 2);

        waiter.abort();
    }

    /// Many acquirers and releasers on a multi-threaded runtime, with the
    /// target raised and halved while they run. Every acquire must
    /// complete; a lost wake-up shows as the 10 s deadline passing instead
    /// of a hung test run. A fixed limiter must also never hand out more
    /// permits than its size.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stress_acquire_and_release_never_hang() {
        async fn run() {
            // The race from the issue: two tasks, one slot, many rounds.
            for _ in 0..2_000 {
                let lim = AdaptiveLimiter::fixed(1).unwrap();
                let tasks: Vec<_> = (0..2)
                    .map(|_| {
                        let lim = lim.clone();
                        tokio::spawn(async move {
                            for _ in 0..4 {
                                drop(lim.acquire().await);
                            }
                        })
                    })
                    .collect();
                for t in tasks {
                    t.await.unwrap();
                }
            }

            // Fixed limiter, 16 tasks on 3 slots: never more than 3 held.
            let lim = AdaptiveLimiter::fixed(3).unwrap();
            let holding = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let tasks: Vec<_> = (0..16)
                .map(|_| {
                    let lim = lim.clone();
                    let holding = Arc::clone(&holding);
                    let peak = Arc::clone(&peak);
                    tokio::spawn(async move {
                        for _ in 0..300 {
                            let permit = lim.acquire().await;
                            let now = holding.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            tokio::task::yield_now().await;
                            holding.fetch_sub(1, Ordering::SeqCst);
                            drop(permit);
                        }
                    })
                })
                .collect();
            for t in tasks {
                t.await.unwrap();
            }
            assert!(
                peak.load(Ordering::SeqCst) <= 3,
                "more than 3 permits held at once"
            );

            // Adaptive limiter: successes raise the target, 429s halve it.
            let lim = AdaptiveLimiter::new(1, 1, 6).unwrap();
            let mut tasks: Vec<_> = (0..16)
                .map(|_| {
                    let lim = lim.clone();
                    tokio::spawn(async move {
                        for _ in 0..300 {
                            let permit = lim.acquire().await;
                            lim.on_success();
                            drop(permit);
                        }
                    })
                })
                .collect();
            let backoff = lim.clone();
            tasks.push(tokio::spawn(async move {
                for _ in 0..20 {
                    backoff.on_rate_limited(0, |_, _, _| {}).await;
                    tokio::task::yield_now().await;
                }
            }));
            for t in tasks {
                t.await.unwrap();
            }
            assert_eq!(lim.inner.active.load(Ordering::SeqCst), 0);
        }

        assert!(
            tokio::time::timeout(Duration::from_secs(10), run())
                .await
                .is_ok(),
            "an acquire waited 10 s: a wake-up was lost"
        );
    }
}
