use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use jiff::{SignedDuration, Timestamp};

use super::{CelledQuota, RateGuard};

/// Sliding-window rate limiter implementation.
///
/// The window is approximated with a ring of `cells` fixed-width buckets
/// (a "sliding window counter"). Requests are attributed to the bucket covering
/// the instant they arrive, and a bucket is evicted once a full `period` has
/// passed since it started. This keeps memory at `O(cells)` regardless of the
/// request rate, at the cost of sub-cell precision: every request inside a
/// bucket shares that bucket's start time, so a burst clustered near the end of
/// a bucket can be forgotten up to one `cell_span` early when the bucket is
/// reused. The error is bounded by a single bucket's worth of requests and
/// shrinks as `cells` grows (note `cells` is capped at `limit`). An exact
/// sliding window would require storing a timestamp per request.
#[derive(Clone, Debug)]
pub struct SlidingGuard {
    cell_start: Instant,
    cell_span: StdDuration,
    // Store completed cells in the shared ring. Keeping the active cell
    // inline lets snapshots share history across same-cell increments.
    counts: Arc<Vec<usize>>,
    active_count: usize,
    head: usize,
    // Only successful requests move these endpoints. The first bucket to
    // expire releases quota, but the store must retain the last one too.
    oldest: usize,
    newest: usize,
    total: usize,
    quota: Option<CelledQuota>,
}

impl Default for SlidingGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl SlidingGuard {
    /// Create a new `SlidingGuard`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cell_start: Instant::now(),
            cell_span: StdDuration::ZERO,
            counts: Arc::new(Vec::new()),
            head: 0,
            oldest: 0,
            newest: 0,
            active_count: 0,
            total: 0,
            quota: None,
        }
    }

    fn reset_window(&mut self, quota: &CelledQuota, now: Instant) {
        self.cell_start = now;
        self.cell_span = Self::cell_span(quota);
        self.counts = Arc::new(vec![0; quota.cells]);
        self.head = 0;
        self.oldest = 0;
        self.newest = 0;
        self.active_count = 1;
        self.total = 1;
    }

    /// Width of a single cell, rounded **up** so the whole ring spans at least
    /// `quota.period`. With truncating division `cells * cell_span` can be
    /// shorter than `period`, which would let the head wrap around and evict a
    /// still-valid request before `period` elapsed.
    fn cell_span(quota: &CelledQuota) -> StdDuration {
        let cells = quota.cells.max(1) as u32;
        let period = quota.period.unsigned_abs();
        let span = period / cells;
        if span.saturating_mul(cells) < period {
            span + StdDuration::from_nanos(1)
        } else {
            span
        }
    }

    fn verify_at(&mut self, quota: &CelledQuota, now: Instant) -> bool {
        let quota = quota.normalized();
        if self.quota.as_ref() != Some(&quota) {
            self.reset_window(&quota, now);
            self.quota = Some(quota);
            return true;
        }
        let period = quota.period.unsigned_abs();
        let delta = now.saturating_duration_since(self.cell_start);
        if delta >= period {
            self.reset_window(&quota, now);
            return true;
        }
        // Advance the head in O(1) over all whole cell spans elapsed since the
        // current cell started, evicting only non-zero buckets inside [oldest..=newest]
        // instead of looping across potentially thousands of empty idle cells.
        let steps = (delta.as_nanos() / self.cell_span.as_nanos()) as usize;
        if steps > 0 {
            let len = self.counts.len();
            let old_head = self.head;
            if self.active_count != 0 {
                Arc::make_mut(&mut self.counts)[old_head] = std::mem::take(&mut self.active_count);
            }
            if self.total > 0 {
                let evict_threshold = len - steps;
                let oldest_age = (old_head + len - self.oldest) % len;
                if oldest_age >= evict_threshold {
                    let newest_age = (old_head + len - self.newest) % len;
                    let counts = Arc::make_mut(&mut self.counts);
                    if newest_age >= evict_threshold {
                        let mut idx = self.oldest;
                        loop {
                            counts[idx] = 0;
                            if idx == self.newest {
                                break;
                            }
                            idx = (idx + 1) % len;
                        }
                        self.total = 0;
                    } else {
                        let mut idx = self.oldest;
                        while (old_head + len - idx) % len >= evict_threshold {
                            let evicted = counts[idx];
                            if evicted != 0 {
                                self.total = self.total.saturating_sub(evicted);
                                counts[idx] = 0;
                            }
                            idx = (idx + 1) % len;
                        }
                        while self.total > 0 && counts[idx] == 0 {
                            idx = (idx + 1) % len;
                        }
                        self.oldest = idx;
                    }
                }
            }
            self.head = (old_head + steps) % len;
            let rem = delta.saturating_sub(self.cell_span.saturating_mul(steps as u32));
            self.cell_start = now - rem;
        }
        if self.total >= quota.limit {
            return false;
        }
        if self.total == 0 {
            self.oldest = self.head;
        }
        self.newest = self.head;
        self.active_count += 1;
        self.total += 1;
        true
    }

    fn time_to_expiry(&self, index: usize, quota: &CelledQuota, now: Instant) -> SignedDuration {
        let age = if index <= self.head {
            self.head - index
        } else {
            self.counts.len() - (index - self.head)
        };
        let elapsed = now.saturating_duration_since(self.cell_start)
            .saturating_add(self.cell_span.saturating_mul(age as u32));
        quota.period - SignedDuration::try_from(elapsed).unwrap_or(quota.period)
    }

    fn expires_at(&self, index: usize, quota: &CelledQuota) -> i64 {
        let remaining = self.time_to_expiry(index, &quota.normalized(), Instant::now());
        Timestamp::now().checked_add(remaining).unwrap_or(if remaining.is_negative() {
            Timestamp::MIN
        } else {
            Timestamp::MAX
        }).as_second()
    }
}

impl RateGuard for SlidingGuard {
    type Quota = CelledQuota;
    async fn verify(&mut self, quota: &Self::Quota) -> bool {
        self.verify_at(quota, Instant::now())
    }

    async fn remaining(&self, quota: &Self::Quota) -> usize {
        let quota = quota.normalized();
        quota.limit.saturating_sub(self.total)
    }

    async fn reset(&self, quota: &Self::Quota) -> i64 {
        self.expires_at(self.oldest, quota)
    }

    async fn retain_until(&self, quota: &Self::Quota) -> i64 {
        self.expires_at(self.newest, quota)
    }

    async fn limit(&self, quota: &Self::Quota) -> usize {
        let quota = quota.normalized();
        quota.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_retries_do_not_extend_either_deadline() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::set_seconds(4, 4, 40);
        let start = Instant::now();
        let at = |seconds| start + StdDuration::from_secs(seconds);
        for second in [0, 0, 20, 21] {
            assert!(guard.verify_at(&quota, at(second)));
        }
        for second in [22, 30, 39] {
            assert!(!guard.verify_at(&quota, at(second)));
            let remaining = |index| guard.time_to_expiry(index, &quota, at(second)).as_secs();
            assert_eq!(remaining(guard.oldest), 40 - second as i64);
            assert_eq!(remaining(guard.newest), 60 - second as i64);
        }
        assert!(guard.verify_at(&quota, at(40)));
        assert_eq!(guard.total, 3);
        assert_eq!(guard.time_to_expiry(guard.oldest, &quota, at(40)).as_secs(), 20);
        assert_eq!(guard.time_to_expiry(guard.newest, &quota, at(40)).as_secs(), 40);
    }

    #[test]
    fn test_sliding_guard_new() {
        let guard = SlidingGuard::new();
        assert!(guard.counts.is_empty());
        assert_eq!(guard.head, 0);
        assert_eq!(guard.total, 0);
        assert!(guard.quota.is_none());
    }

    #[test]
    fn test_sliding_guard_default() {
        let guard = SlidingGuard::default();
        assert!(guard.counts.is_empty());
        assert_eq!(guard.head, 0);
        assert_eq!(guard.total, 0);
        assert!(guard.quota.is_none());
    }

    #[test]
    fn test_sliding_guard_debug() {
        let guard = SlidingGuard::new();
        let debug_str = format!("{guard:?}");
        assert!(debug_str.contains("SlidingGuard"));
        assert!(debug_str.contains("cell_start"));
        assert!(debug_str.contains("counts"));
    }

    #[test]
    fn test_sliding_guard_clone() {
        let guard = SlidingGuard::new();
        let cloned = guard.clone();
        assert_eq!(guard.head, cloned.head);
        assert_eq!(guard.counts, cloned.counts);
        assert_eq!(guard.total, cloned.total);
    }

    #[tokio::test]
    async fn cloned_snapshots_share_buckets_until_the_cell_changes() {
        let quota = CelledQuota::per_hour(10_000, 1024);
        let mut guard = SlidingGuard::new();
        let start = Instant::now();
        assert!(guard.verify_at(&quota, start));
        let snapshot = guard.clone();
        assert!(guard.verify_at(&quota, start));
        assert!(Arc::ptr_eq(&guard.counts, &snapshot.counts));
        assert_eq!(snapshot.remaining(&quota).await, 9_999);
        assert_eq!(guard.remaining(&quota).await, 9_998);

        assert!(guard.verify_at(&quota, start + guard.cell_span));
        assert!(!Arc::ptr_eq(&guard.counts, &snapshot.counts));
        assert_eq!(guard.counts[0], 2);
        assert_eq!(guard.remaining(&quota).await, 9_997);
        assert_eq!(snapshot.remaining(&quota).await, 9_999);
    }

    #[tokio::test]
    async fn test_sliding_guard_verify_first_request() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::per_second(5, 2);

        let result = guard.verify(&quota).await;
        assert!(result);
        assert!(!guard.counts.is_empty());
        assert_eq!(guard.total, 1);
        assert!(guard.quota.is_some());
    }

    #[tokio::test]
    async fn test_sliding_guard_verify_within_limit() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::per_second(3, 2);

        assert!(guard.verify(&quota).await);
        assert!(guard.verify(&quota).await);
        assert!(guard.verify(&quota).await);
    }

    #[tokio::test]
    async fn test_sliding_guard_verify_exceeds_limit() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::per_second(2, 2);

        assert!(guard.verify(&quota).await);
        assert!(guard.verify(&quota).await);
        assert!(!guard.verify(&quota).await);
    }

    #[tokio::test]
    async fn test_sliding_guard_verify_zero_cells() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(5, 0, SignedDuration::from_secs(1));

        // Zero cells should be treated as 1
        assert!(guard.verify(&quota).await);
        assert_eq!(guard.counts.len(), 1);
    }

    #[tokio::test]
    async fn test_sliding_guard_verify_zero_limit() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::per_second(0, 2);

        assert!(guard.verify(&quota).await);
        assert!(!guard.verify(&quota).await);
        assert_eq!(guard.limit(&quota).await, 1);
        assert_eq!(guard.remaining(&quota).await, 0);
    }

    #[tokio::test]
    async fn test_sliding_guard_normalizes_tiny_cell_span() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(10, 10, SignedDuration::from_nanos(1));

        assert!(guard.verify(&quota).await);
        assert_eq!(guard.counts.len(), 1);
        assert!(guard.cell_span > StdDuration::ZERO);
    }

    #[tokio::test]
    async fn test_sliding_guard_verify_cells_greater_than_limit() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(3, 10, SignedDuration::from_secs(1));

        // Cells should be clamped to limit
        assert!(guard.verify(&quota).await);
        assert_eq!(guard.counts.len(), 3);
    }

    #[tokio::test]
    async fn test_sliding_guard_clamped_cells_keep_counting() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(3, 10, SignedDuration::from_secs(1));

        assert!(guard.verify(&quota).await);
        assert!(guard.verify(&quota).await);
        assert!(guard.verify(&quota).await);
        assert!(!guard.verify(&quota).await);
        assert_eq!(guard.counts.len(), 3);
        assert_eq!(
            guard.total,
            guard.active_count + guard.counts.iter().sum::<usize>()
        );
    }

    #[tokio::test]
    async fn test_sliding_guard_verify_reset_after_period() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(2, 2, SignedDuration::from_millis(100));

        assert!(guard.verify(&quota).await);
        assert!(guard.verify(&quota).await);
        assert!(!guard.verify(&quota).await);

        // Wait for period to expire
        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        // Should be allowed again
        assert!(guard.verify(&quota).await);
    }

    #[tokio::test]
    async fn test_sliding_guard_remaining() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::per_second(5, 2);

        guard.verify(&quota).await;
        let remaining = guard.remaining(&quota).await;
        assert!(remaining < 5);
        assert_eq!(remaining, 4);

        guard.verify(&quota).await;
        let remaining2 = guard.remaining(&quota).await;
        assert!(remaining2 < remaining);
        assert_eq!(remaining2, 3);
    }

    #[tokio::test]
    async fn test_sliding_guard_remaining_saturating() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::per_second(2, 2);

        guard.verify(&quota).await;
        guard.verify(&quota).await;
        guard.verify(&quota).await;

        // Should not underflow
        let remaining = guard.remaining(&quota).await;
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn test_sliding_guard_limit() {
        let guard = SlidingGuard::new();
        let quota = CelledQuota::per_second(10, 3);

        assert_eq!(guard.limit(&quota).await, 10);
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test]
    async fn extreme_period_keeps_the_default_store_window_active() {
        use crate::{MokaStore, RateStore};

        let store = MokaStore::<String, SlidingGuard>::default();
        let quota = CelledQuota::set_seconds(1, 1, i64::MAX);
        let guard = SlidingGuard::new();
        let first = store
            .verify_guard("key".into(), &guard, &quota)
            .await
            .unwrap();
        assert!(first.allowed);
        assert_eq!(first.guard.reset(&quota).await, Timestamp::MAX.as_second());
        assert!(
            !store
                .verify_guard("key".into(), &guard, &quota)
                .await
                .unwrap()
                .allowed
        );
    }

    #[tokio::test]
    async fn test_sliding_guard_reset_timestamp() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::per_second(5, 2);

        guard.verify(&quota).await;

        let reset_time = guard.reset(&quota).await;
        let now = Timestamp::now().as_second();

        // Reset time should be approximately 1 second from now
        assert!(reset_time > now);
        assert!(reset_time <= now + 2);
    }

    #[tokio::test]
    async fn test_sliding_guard_quota_change() {
        let mut guard = SlidingGuard::new();
        let quota1 = CelledQuota::per_second(2, 2);
        let quota2 = CelledQuota::per_second(5, 3);

        assert!(guard.verify(&quota1).await);
        assert!(guard.verify(&quota1).await);
        assert!(!guard.verify(&quota1).await);

        // Change quota should reset
        assert!(guard.verify(&quota2).await);
        assert_eq!(guard.counts.len(), 3);
    }

    #[tokio::test]
    async fn test_sliding_guard_ring_span_covers_period() {
        // Regression test: `period / cells` truncates, so the ring
        // (`cells * cell_span`) could span slightly less than `period`. When it
        // does, advancing over a near-full period wraps the head all the way
        // around and evicts a request that is still inside the window. The ring
        // must always cover at least the full period.
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(9, 3, SignedDuration::from_secs(1)); // 1s / 3 is not exact
        assert!(guard.verify(&quota).await);

        let normalized = quota.normalized();
        let ring = guard.cell_span * (normalized.cells as u32);
        assert!(
            ring >= normalized.period.unsigned_abs(),
            "ring span {ring:?} shorter than period {:?}",
            normalized.period
        );
    }

    #[tokio::test]
    async fn test_sliding_guard_window_slides_with_small_gaps() {
        // Regression test: cell boundaries must be anchored in absolute time.
        // With several requests spaced closer than one cell span, but whose
        // cumulative elapsed time exceeds a cell span, the head must still
        // advance. The previous implementation reset `cell_start` to `now` on
        // every request, so `delta` only ever measured the inter-request gap
        // and the window never slid (head stayed at 0 forever).
        let mut guard = SlidingGuard::new();
        // High limit so requests are never rejected. Many cells over a long
        // period (cell_span = 200ms) so the head provably advances at least once
        // but cannot wrap all the way back to 0 within the test, even if the
        // wall-clock sleeps overshoot substantially on a loaded CI worker.
        let quota = CelledQuota::new(100, 10, SignedDuration::from_millis(2000));
        let cells = quota.normalized().cells;

        assert!(guard.verify(&quota).await);
        // Six gaps of 50ms each are individually smaller than one 200ms cell
        // span, but cumulatively (>=300ms) exceed it, so the head must advance.
        for _ in 0..6 {
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            assert!(guard.verify(&quota).await);
        }

        assert!(
            guard.head > 0 && guard.head < cells,
            "sliding window head did not advance as expected, head={} cells={cells}",
            guard.head
        );
    }

    #[tokio::test]
    async fn test_sliding_guard_multiple_cells() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(10, 5, SignedDuration::from_secs(1));

        guard.verify(&quota).await;

        assert_eq!(guard.counts.len(), 5);
    }

    #[tokio::test]
    async fn test_sliding_guard_fixed_interval_should_not_reject() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(4, 4, SignedDuration::from_secs(10));
        let mut now = Instant::now();

        assert!(guard.verify_at(&quota, now));

        for request_index in 2..=12 {
            now += StdDuration::from_secs(3);
            assert!(
                guard.verify_at(&quota, now),
                "request {request_index} rejected, head={}, counts={:?}",
                guard.head,
                guard.counts
            );
            assert_eq!(
                guard.total,
                guard.active_count + guard.counts.iter().sum::<usize>()
            );
        }
    }

    #[test]
    fn rejected_retries_do_not_extend_lockout() {
        let mut guard = SlidingGuard::new();
        let quota = CelledQuota::new(2, 2, SignedDuration::from_secs(10));
        let start = Instant::now();

        // Fill the quota of 2 requests in cell 0 (t = 0s).
        assert!(guard.verify_at(&quota, start));
        assert!(guard.verify_at(&quota, start + StdDuration::from_secs(1)));
        assert_eq!(guard.total, 2);

        // Retrying while rate-limited in both cell 0 (t = 2s) and cell 1 (t = 6s)
        // must be rejected without consuming future bucket capacity.
        assert!(!guard.verify_at(&quota, start + StdDuration::from_secs(2)));
        assert_eq!(guard.total, 2);
        assert!(!guard.verify_at(&quota, start + StdDuration::from_secs(6)));
        assert_eq!(guard.total, 2);
        assert_eq!(guard.counts[guard.head], 0);

        // Once the initial 10s window slides past cell 0 (t = 11s), the client
        // immediately regains its full quota despite having retried at t = 6s.
        assert!(guard.verify_at(&quota, start + StdDuration::from_secs(11)));
        assert!(guard.verify_at(&quota, start + StdDuration::from_secs(11)));
        assert!(!guard.verify_at(&quota, start + StdDuration::from_secs(11)));
    }

    #[test]
    fn large_cell_jump_evicts_and_advances_in_constant_steps() {
        let mut guard = SlidingGuard::new();
        // 1,000,000 cells over 1,000s (1ms per cell).
        let quota = CelledQuota::set_seconds(1_000_000, 1_000_000, 1_000);
        let start = Instant::now();

        assert!(guard.verify_at(&quota, start));
        assert!(guard.verify_at(&quota, start + StdDuration::from_secs(200)));
        assert_eq!(guard.total, 2);

        // Jump forward 799.999s (total 999.999s < 1000s): neither cell has expired yet.
        let near_end = start + StdDuration::from_millis(999_999);
        assert!(guard.verify_at(&quota, near_end));
        assert_eq!(guard.head, 999_999);
        assert_eq!(guard.total, 3);

        // Advance 2ms (t = 1000.001s, delta = 2ms < period): cell 0 expires, cells at 200s and 999.999s remain.
        let after_first_expiry = start + StdDuration::from_millis(1_000_001);
        assert!(guard.verify_at(&quota, after_first_expiry));
        assert_eq!(guard.head, 1);
        assert_eq!(guard.total, 3);
        assert_eq!(guard.oldest, 200_000);
    }
}
