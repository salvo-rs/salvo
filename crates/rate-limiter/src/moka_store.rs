use std::collections::BTreeMap;
use std::convert::Infallible;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use moka::Expiry;
use moka::future::Cache as MokaCache;
use moka::ops::compute;

use super::{RateGuard, RateLimitState, RateStore};

const DEFAULT_MAX_CAPACITY: u64 = 100_000;
const DEFAULT_TIME_TO_IDLE: Duration = Duration::from_secs(60 * 60);
const OPPORTUNISTIC_EXPIRED_SWEEP_BATCH: usize = 64;

/// A bounded, in-memory store for rate limiter state.
///
/// Guards verified through [`RateStore::verify_guard`] are retained until at
/// least their reported retention deadline, even when the idle duration is shorter.
/// Expired entries are proactively reclaimed ahead of capacity eviction so expired
/// one-shot keys do not displace active blocked buckets. Capacity eviction across
/// concurrently live keys and process restarts can still discard active guards and
/// restore quota early. Use a persistent shared store for strict quotas across
/// restarts or multiple server processes.
#[derive(Debug)]
pub struct MokaStore<K, G>
where
    K: Hash + Eq + Send + Sync + Clone + 'static,
    G: RateGuard,
{
    inner: MokaCache<K, StoredGuard<G>>,
    time_to_idle: Option<Duration>,
    max_capacity: Option<u64>,
    next_seq: AtomicU64,
    expirations: Arc<Mutex<BTreeMap<(Instant, u64), K>>>,
}

#[derive(Clone, Debug)]
struct StoredGuard<G> {
    guard: G,
    retain_for: Duration,
    expires_at: Option<Instant>,
    seq: u64,
}

#[derive(Debug)]
struct GuardExpiry {
    time_to_idle: Duration,
}

impl<K, G> Expiry<K, StoredGuard<G>> for GuardExpiry {
    fn expire_after_create(
        &self,
        _key: &K,
        value: &StoredGuard<G>,
        _at: Instant,
    ) -> Option<Duration> {
        Some(value.retain_for.max(self.time_to_idle))
    }

    fn expire_after_read(
        &self,
        _key: &K,
        _value: &StoredGuard<G>,
        _at: Instant,
        remaining: Option<Duration>,
        _modified_at: Instant,
    ) -> Option<Duration> {
        Some(remaining.unwrap_or_default().max(self.time_to_idle))
    }

    fn expire_after_update(
        &self,
        _key: &K,
        value: &StoredGuard<G>,
        _at: Instant,
        _remaining: Option<Duration>,
    ) -> Option<Duration> {
        Some(value.retain_for.max(self.time_to_idle))
    }
}
impl<K, G> Default for MokaStore<K, G>
where
    K: Hash + Eq + Send + Sync + Clone + 'static,
    G: RateGuard,
{
    fn default() -> Self {
        Self::new()
    }
}
impl<K, G> MokaStore<K, G>
where
    K: Hash + Eq + Send + Sync + Clone + 'static,
    G: RateGuard,
{
    /// Create a new `MokaStore`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity_and_time_to_idle(DEFAULT_MAX_CAPACITY, DEFAULT_TIME_TO_IDLE)
    }

    /// Create a new `MokaStore` with a maximum number of identifiers.
    #[must_use]
    pub fn with_max_capacity(max_capacity: u64) -> Self {
        Self::with_capacity_and_time_to_idle(max_capacity, DEFAULT_TIME_TO_IDLE)
    }

    /// Create a new `MokaStore` with a maximum number of identifiers and idle eviction.
    ///
    /// The idle duration is extended when necessary to retain guards until their
    /// retention deadline. The capacity limit can still evict guards earlier.
    #[must_use]
    pub fn with_capacity_and_time_to_idle(max_capacity: u64, time_to_idle: Duration) -> Self {
        let expirations: Arc<Mutex<BTreeMap<(Instant, u64), K>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let listener_expirations = Arc::clone(&expirations);
        Self {
            inner: MokaCache::builder()
                .max_capacity(max_capacity)
                .expire_after(GuardExpiry { time_to_idle })
                .eviction_listener(move |_key, value: StoredGuard<G>, _cause| {
                    if let Some(expires_at) = value.expires_at {
                        listener_expirations
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&(expires_at, value.seq));
                    }
                })
                .build(),
            time_to_idle: Some(time_to_idle),
            max_capacity: Some(max_capacity),
            next_seq: AtomicU64::new(1),
            expirations,
        }
    }

    /// Create an unbounded `MokaStore`.
    ///
    /// Prefer [`MokaStore::new`] or [`MokaStore::with_max_capacity`] for public services where
    /// attackers can create high-cardinality identifiers.
    #[deprecated(
        note = "unbounded rate-limiter stores grow without limit under spoofed or rotating keys and risk OOM; use MokaStore::new() or MokaStore::with_max_capacity(...)"
    )]
    #[must_use]
    pub fn unbounded() -> Self {
        Self {
            inner: MokaCache::new(u64::MAX),
            time_to_idle: None,
            max_capacity: None,
            next_seq: AtomicU64::new(1),
            expirations: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    fn hard_expiration_index_cap(max_capacity: u64) -> usize {
        usize::try_from(max_capacity)
            .unwrap_or(usize::MAX)
            .saturating_mul(2)
            .max(OPPORTUNISTIC_EXPIRED_SWEEP_BATCH)
    }

    async fn reclaim_expired(&self, now: Instant) {
        let Some(max_capacity) = self.max_capacity else {
            return;
        };
        let near_capacity = self.inner.entry_count().saturating_add(1) >= max_capacity;
        let max_pops = if near_capacity {
            usize::MAX
        } else {
            OPPORTUNISTIC_EXPIRED_SWEEP_BATCH
        };
        let mut due = Vec::new();
        {
            let mut index = self.expirations.lock().unwrap_or_else(|e| e.into_inner());
            while due.len() < max_pops {
                let Some((&(expires_at, _), _)) = index.first_key_value() else {
                    break;
                };
                if expires_at > now {
                    break;
                }
                if let Some((( _exp, seq), key)) = index.pop_first() {
                    due.push((seq, key));
                }
            }
        }
        if due.is_empty() {
            if near_capacity {
                self.inner.run_pending_tasks().await;
            }
            return;
        }
        for (item_seq, key) in due {
            // Perform all removals strictly inside Moka's per-key serialized computation
            // (`ValueInitializer` waiter lock). When `GuardExpiry` has already hidden an
            // expired entry, Moka passes `current = None` while the expired node still
            // occupies a table/policy slot until invalidated; returning `Op::Remove` on
            // `None` runs `invalidate_with_hash` under the same per-key lock without
            // risking a post-lock clobber of a concurrently inserted fresh guard (which
            // would instead appear as `Some(existing)` with a newer `seq` and future
            // `expires_at`, returning `Op::Nop`).
            let _ = self
                .inner
                .entry(key)
                .and_compute_with(|current| async move {
                    let Some(existing) = current else {
                        return compute::Op::Remove;
                    };
                    let val = existing.value();
                    if val.seq == item_seq || val.expires_at.is_some_and(|exp| exp <= now) {
                        compute::Op::Remove
                    } else {
                        compute::Op::Nop
                    }
                })
                .await;
        }
        // Flush Moka's pending maintenance tasks (including entries already hidden by
        // `GuardExpiry` and queued eviction-listener callbacks) so physical capacity slots
        // are freed before inserting new keys.
        self.inner.run_pending_tasks().await;
    }
}

impl<K, G> RateStore for MokaStore<K, G>
where
    K: Hash + Eq + Send + Sync + Clone + 'static,
    G: RateGuard,
{
    type Error = Infallible;
    type Key = K;
    type Guard = G;

    async fn verify_guard(
        &self,
        key: Self::Key,
        refer: &Self::Guard,
        quota: &<Self::Guard as RateGuard>::Quota,
    ) -> Result<RateLimitState<Self::Guard>, Self::Error> {
        if self.time_to_idle.is_some() {
            self.reclaim_expired(Instant::now()).await;
        }

        // Moka awaits this FnOnce while serializing this key. Borrow the result
        // slot instead of allocating an Arc<AtomicBool> for every verification.
        let mut allowed = false;
        let allowed_out = &mut allowed;
        let mut need_flush_evictions = false;
        let flush_out = &mut need_flush_evictions;
        let tti = self.time_to_idle;
        let max_capacity = self.max_capacity;
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let key_for_index = key.clone();
        let expirations = &self.expirations;

        let result = self
            .inner
            .entry(key)
            .and_compute_with(|entry| async move {
                let (mut guard, prev_exp) = match entry {
                    Some(existing) => {
                        let old = existing.into_value();
                        (old.guard, old.expires_at.map(|exp| (exp, old.seq)))
                    }
                    None => (refer.clone(), None),
                };
                let verified = guard.verify(quota).await;
                let (retain_for, expires_at) = if let Some(time_to_idle) = tti {
                    // retain_until() is expressed in whole Unix seconds. Retain through
                    // that whole second so rounding cannot expire a live window.
                    let now = jiff::Timestamp::now().as_second();
                    let seconds = guard
                        .retain_until(quota)
                        .await
                        .saturating_sub(now)
                        .saturating_add(1)
                        .max(0);
                    let retain_for = Duration::from_secs(seconds as u64);
                    let ttl = retain_for.max(time_to_idle);
                    let expires_at = Instant::now().checked_add(ttl);
                    {
                        let mut index = expirations.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(prev_key) = prev_exp {
                            index.remove(&prev_key);
                        }
                        if let Some(exp) = expires_at {
                            index.insert((exp, seq), key_for_index);
                        }
                        if let Some(cap) = max_capacity {
                            let hard_cap = Self::hard_expiration_index_cap(cap);
                            if index.len() > hard_cap {
                                *flush_out = true;
                                while index.len() > hard_cap {
                                    let _ = index.pop_last();
                                }
                            }
                        }
                    }
                    (retain_for, expires_at)
                } else {
                    // Unbounded stores do not expire entries. Custom guards may
                    // perform expensive work in reset(), so do not call it here.
                    (Duration::ZERO, None)
                };
                *allowed_out = verified;
                compute::Op::Put(StoredGuard {
                    guard,
                    retain_for,
                    expires_at,
                    seq,
                })
            })
            .await;

        if need_flush_evictions {
            self.inner.run_pending_tasks().await;
        }

        let Some(entry) = result.into_entry() else {
            unreachable!("MokaStore verify_guard always stores an updated guard");
        };
        Ok(RateLimitState {
            allowed,
            guard: entry.into_value().guard,
        })
    }
}

#[cfg(all(test, feature = "fixed-guard"))]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{BasicQuota, FixedGuard};

    #[tokio::test]
    #[allow(deprecated)]
    async fn unbounded_store_enforces_quota_without_querying_reset() {
        #[derive(Clone)]
        struct CountingGuard {
            inner: FixedGuard,
            reset_calls: Arc<AtomicUsize>,
        }

        impl RateGuard for CountingGuard {
            type Quota = BasicQuota;

            async fn verify(&mut self, quota: &BasicQuota) -> bool {
                self.inner.verify(quota).await
            }

            async fn remaining(&self, quota: &BasicQuota) -> usize {
                self.inner.remaining(quota).await
            }

            async fn reset(&self, quota: &BasicQuota) -> i64 {
                self.reset_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.reset(quota).await
            }

            async fn limit(&self, quota: &BasicQuota) -> usize {
                self.inner.limit(quota).await
            }
        }

        let reset_calls = Arc::new(AtomicUsize::new(0));
        let refer = CountingGuard {
            inner: FixedGuard::new(),
            reset_calls: Arc::clone(&reset_calls),
        };
        let quota = BasicQuota::set_hours(1, 24);
        let store = MokaStore::<String, CountingGuard>::unbounded();
        assert!(
            store
                .verify_guard("client".into(), &refer, &quota)
                .await
                .unwrap()
                .allowed
        );
        assert!(
            !store
                .verify_guard("client".into(), &refer, &quota)
                .await
                .unwrap()
                .allowed
        );
        assert_eq!(reset_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn idle_eviction_keeps_an_unexpired_quota() {
        let store = MokaStore::<String, FixedGuard>::with_capacity_and_time_to_idle(
            100,
            Duration::from_millis(50),
        );
        let quota = BasicQuota::set_hours(1, 24);
        let refer = FixedGuard::new();
        assert!(
            store
                .verify_guard("client".into(), &refer, &quota)
                .await
                .unwrap()
                .allowed
        );
        assert!(
            !store
                .verify_guard("client".into(), &refer, &quota)
                .await
                .unwrap()
                .allowed
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !store
                .verify_guard("client".into(), &refer, &quota)
                .await
                .unwrap()
                .allowed
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn verify_guard_enforces_fixed_limit_concurrently() {
        let store = Arc::new(MokaStore::<String, FixedGuard>::default());
        let quota = Arc::new(BasicQuota::per_second(10));
        let refer = Arc::new(FixedGuard::new());
        let allowed_count = Arc::new(AtomicUsize::new(0));
        let key = "shared_client".to_owned();

        let mut handles = Vec::new();
        for _ in 0..30 {
            let store = Arc::clone(&store);
            let quota = Arc::clone(&quota);
            let refer = Arc::clone(&refer);
            let allowed_count = Arc::clone(&allowed_count);
            let key = key.clone();

            handles.push(tokio::spawn(async move {
                let state = store.verify_guard(key, &refer, &quota).await.unwrap();
                if state.allowed {
                    allowed_count.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        assert_eq!(allowed_count.load(Ordering::SeqCst), 10);
    }

    #[test]
    fn new_uses_bounded_cache_defaults() {
        let store = MokaStore::<String, FixedGuard>::new();
        assert_eq!(
            store.inner.policy().max_capacity(),
            Some(DEFAULT_MAX_CAPACITY)
        );
    }

    #[tokio::test]
    async fn expired_entries_are_reclaimed_before_evicting_live_blocked_bucket() {
        #[derive(Clone, Debug)]
        struct DualTtlGuard {
            blocked_client: bool,
            hits: usize,
        }

        impl RateGuard for DualTtlGuard {
            type Quota = usize;

            async fn verify(&mut self, quota: &usize) -> bool {
                self.hits += 1;
                if self.hits == 1 && *quota == 999 {
                    self.blocked_client = true;
                }
                self.hits <= 1
            }

            async fn remaining(&self, _quota: &usize) -> usize {
                usize::from(self.hits == 0)
            }

            async fn reset(&self, _quota: &usize) -> i64 {
                if self.blocked_client {
                    jiff::Timestamp::now().as_second() + 3600
                } else {
                    jiff::Timestamp::now().as_second() - 5
                }
            }

            async fn limit(&self, _quota: &usize) -> usize {
                1
            }
        }

        let store = MokaStore::<String, DualTtlGuard>::with_capacity_and_time_to_idle(
            128,
            Duration::from_millis(25),
        );
        let refer = DualTtlGuard {
            blocked_client: false,
            hits: 0,
        };

        // Block `"attacker"` for 1 hour (2nd hit denied).
        assert!(
            store
                .verify_guard("attacker".into(), &refer, &999)
                .await
                .unwrap()
                .allowed
        );
        assert!(
            !store
                .verify_guard("attacker".into(), &refer, &999)
                .await
                .unwrap()
                .allowed
        );

        // Flood 640 short-lived keys (5x `max_capacity = 128`) across 10 waves after each
        // wave expires; expired keys are reclaimed ahead of capacity eviction so `"attacker"`
        // stays resident and blocked.
        for batch in 0..10 {
            for idx in 0..64 {
                let key = format!("ephemeral-{batch}-{idx}");
                let _ = store.verify_guard(key, &refer, &1).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        assert!(
            !store
                .verify_guard("attacker".into(), &refer, &999)
                .await
                .unwrap()
                .allowed,
            "live blocked bucket must not be evicted by expired ephemeral keys"
        );

        // High-cardinality capacity-eviction flood with 1-hour TTL: auxiliary expiration
        // metadata must stay strictly bounded even when 2,000 live keys exceed `max_capacity = 64`.
        let bounded_store = MokaStore::<String, FixedGuard>::with_capacity_and_time_to_idle(
            64,
            Duration::from_secs(3600),
        );
        let fixed_refer = FixedGuard::new();
        let fixed_quota = BasicQuota::per_hour(10);
        for i in 0..2_000 {
            let _ = bounded_store
                .verify_guard(format!("flood-{i}"), &fixed_refer, &fixed_quota)
                .await
                .unwrap();
        }
        bounded_store.inner.run_pending_tasks().await;
        let index_len = bounded_store.expirations.lock().unwrap().len();
        assert!(
            index_len <= MokaStore::<String, FixedGuard>::hard_expiration_index_cap(64),
            "auxiliary expiration index leaked: len={index_len}"
        );
    }
}
