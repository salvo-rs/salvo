//! Memory store module.
use std::borrow::Borrow;
use std::convert::Infallible;
use std::fmt::{self, Debug, Formatter};
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use moka::future::Cache as MokaCache;
use moka::future::CacheBuilder as MokaCacheBuilder;
use moka::notification::RemovalCause;

use super::{CacheStore, CachedEntry};

/// Default maximum entry capacity for [`MokaStore::builder`].
const DEFAULT_MAX_CAPACITY: u64 = 10_000;

/// A builder for [`MokaStore`].
pub struct Builder<K> {
    inner: MokaCacheBuilder<K, CachedEntry, MokaCache<K, CachedEntry>>,
}

impl<K> Debug for Builder<K> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builder").finish()
    }
}
impl<K> Builder<K>
where
    K: Hash + Eq + Send + Sync + Clone + 'static,
{
    /// Sets the initial capacity (number of entries) of the cache.
    #[must_use] pub fn initial_capacity(mut self, capacity: usize) -> Self {
        self.inner = self.inner.initial_capacity(capacity);
        self
    }

    /// Sets the max capacity of the cache.
    ///
    /// By default this counts the **number of entries**, not their total size in
    /// bytes. Since cached entries hold full response bodies, a cache bounded
    /// only by entry count can still grow unbounded in memory when individual
    /// responses are large. To bound by bytes instead, set a [`weigher`] that
    /// returns each entry's size; `max_capacity` is then interpreted as the
    /// maximum total weight.
    ///
    /// [`weigher`]: Self::weigher
    #[must_use] pub fn max_capacity(mut self, capacity: u64) -> Self {
        self.inner = self.inner.max_capacity(capacity);
        self
    }

    /// Sets a weigher that returns the size of each entry, so that
    /// [`max_capacity`](Self::max_capacity) bounds the cache by total weight
    /// (e.g. bytes) rather than entry count.
    ///
    /// A common choice is the cached body's byte length, which keeps memory use
    /// bounded even when a few responses are very large.
    #[must_use]
    pub fn weigher(
        mut self,
        weigher: impl Fn(&K, &CachedEntry) -> u32 + Send + Sync + 'static,
    ) -> Self {
        self.inner = self.inner.weigher(weigher);
        self
    }

    /// Bounds the cache by approximate total cached payload and header bytes
    /// rather than entry count, configuring both [`Self::max_capacity`] and a
    /// byte-level [`Self::weigher`].
    ///
    /// Each entry is weighed by its [`CachedBody::byte_len`](crate::CachedBody::byte_len)
    /// plus both its stored response headers and [`CachedEntry::outer_header_context`]
    /// header names and values (with a minimum weight of `1` so empty responses
    /// still consume capacity).
    #[must_use]
    pub fn max_byte_capacity(self, max_bytes: u64) -> Self {
        fn header_map_bytes(headers: &salvo_core::http::HeaderMap) -> usize {
            headers.iter().fold(0usize, |acc, (name, val)| {
                acc.saturating_add(name.as_str().len())
                    .saturating_add(val.as_bytes().len())
            })
        }

        self.weigher(|_key, entry| {
            let header_bytes = header_map_bytes(&entry.headers).saturating_add(
                entry
                    .outer_header_context()
                    .map_or(0, header_map_bytes),
            );
            let total = entry.body.byte_len().saturating_add(header_bytes).max(1);
            u32::try_from(total).unwrap_or(u32::MAX)
        })
        .max_capacity(max_bytes)
    }

    /// Sets the time to idle of the cache.
    ///
    /// A cached entry will expire after the specified duration has passed since `get`
    /// or `insert`.
    ///
    /// # Panics
    ///
    /// `CacheBuilder::build*` methods will panic if the given `duration` is longer
    /// than 1000 years. This is done to protect against overflow when computing key
    /// expiration.
    #[must_use] pub fn time_to_idle(mut self, duration: Duration) -> Self {
        self.inner = self.inner.time_to_idle(duration);
        self
    }

    /// Sets the time to live of the cache.
    ///
    /// A cached entry will expire after the specified duration has passed since
    /// `insert`.
    ///
    /// # Panics
    ///
    /// `CacheBuilder::build*` methods will panic if the given `duration` is longer
    /// than 1000 years. This is done to protect against overflow when computing key
    /// expiration.
    #[must_use] pub fn time_to_live(mut self, duration: Duration) -> Self {
        self.inner = self.inner.time_to_live(duration);
        self
    }

    /// Sets the eviction listener closure to the cache.
    ///
    /// # Panics
    ///
    /// It is very important to ensure the listener closure does not panic. Otherwise,
    /// the cache will stop calling the listener after a panic. This is intended
    /// behavior because the cache cannot know whether it is memory safe to
    /// call the panicked listener again.
    #[must_use]
    pub fn eviction_listener(
        mut self,
        listener: impl Fn(Arc<K>, CachedEntry, RemovalCause) + Send + Sync + 'static,
    ) -> Self {
        self.inner = self.inner.eviction_listener(listener);
        self
    }

    /// Build a [`MokaStore`].
    ///
    /// # Panics
    ///
    /// Panics if configured with either `time_to_live` or `time_to_idle` higher than
    /// 1000 years. This is done to protect against overflow when computing key
    /// expiration.
    #[must_use] pub fn build(self) -> MokaStore<K> {
        MokaStore {
            inner: self.inner.build(),
        }
    }
}
/// A simple in-memory store for the cache.
pub struct MokaStore<K> {
    inner: MokaCache<K, CachedEntry>,
}

impl<K> Debug for MokaStore<K> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("MokaStore").finish()
    }
}
impl<K> MokaStore<K>
where
    K: Hash + Eq + Send + Sync + Clone + 'static,
{
    /// Create a new `MokaStore` bounded by `max_capacity` cached entries.
    ///
    /// To bound aggregate memory by cached body + header bytes instead of entry count, use
    /// [`Self::with_max_byte_capacity`] or [`Builder::max_byte_capacity`].
    #[must_use]
    pub fn new(max_capacity: u64) -> Self {
        Self {
            inner: MokaCache::new(max_capacity),
        }
    }

    /// Creates a `MokaStore` bounded by approximate total cached payload and header bytes
    /// (`max_bytes`) rather than entry count.
    #[must_use]
    pub fn with_max_byte_capacity(max_bytes: u64) -> Self {
        Self::builder().max_byte_capacity(max_bytes).build()
    }

    /// Returns a [`Builder`], which can build a `MokaStore`.
    ///
    /// Defaults to a maximum capacity of `10,000` entries so an unconfigured
    /// builder remains bounded; call [`Builder::max_capacity`] to customize it.
    #[must_use]
    pub fn builder() -> Builder<K> {
        Builder {
            inner: MokaCache::builder().max_capacity(DEFAULT_MAX_CAPACITY),
        }
    }
}

impl<K> CacheStore for MokaStore<K>
where
    K: Hash + Eq + Send + Sync + Clone + 'static,
{
    type Error = Infallible;
    type Key = K;

    async fn load_entry<Q>(&self, key: &Q) -> Option<CachedEntry>
    where
        Self::Key: Borrow<Q>,
        Q: Hash + Eq + Sync,
    {
        self.inner.get(key).await
    }

    async fn save_entry(&self, key: Self::Key, entry: CachedEntry) -> Result<(), Self::Error> {
        self.inner.insert(key, entry).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use salvo_core::http::{HeaderMap, StatusCode};
    use crate::{CachedBody, CachedEntry};

    #[tokio::test]
    async fn test_moka_store() {
        let store = MokaStore::new(100);
        let key = "test_key".to_owned();
        let entry = CachedEntry {
            status: Some(StatusCode::OK),
            headers: HeaderMap::new(),
            body: CachedBody::Once("test_body".into()),
            outer_headers: None,
        };
        store.save_entry(key.clone(), entry.clone()).await.unwrap();
        let loaded_entry = store.load_entry(&key).await.unwrap();
        assert_eq!(loaded_entry.status, entry.status);
        assert_eq!(loaded_entry.body, entry.body);
    }

    #[tokio::test]
    async fn test_moka_store_builder() {
        let store = MokaStore::<String>::builder()
            .initial_capacity(50)
            .max_capacity(100)
            .time_to_live(Duration::from_secs(1))
            .time_to_idle(Duration::from_secs(1))
            .build();
        let key = "test_key".to_owned();
        let entry = CachedEntry {
            status: Some(StatusCode::OK),
            headers: HeaderMap::new(),
            body: CachedBody::Once("test_body".into()),
            outer_headers: None,
        };
        store.save_entry(key.clone(), entry.clone()).await.unwrap();
        let loaded_entry = store.load_entry(&key).await.unwrap();
        assert_eq!(loaded_entry.status, entry.status);
        assert_eq!(loaded_entry.body, entry.body);

        tokio::time::sleep(Duration::from_secs(2)).await;
        let loaded_entry = store.load_entry(&key).await;
        assert!(loaded_entry.is_none());
    }
    
    #[test]
    fn test_builder_debug() {
        let builder = MokaStore::<String>::builder();
        let dbg_str = format!("{builder:?}");
        assert_eq!(dbg_str, "Builder");
    }

    #[test]
    fn test_moka_store_debug() {
        let store = MokaStore::<String>::new(100);
        let dbg_str = format!("{store:?}");
        assert_eq!(dbg_str, "MokaStore");
    }
    
    #[tokio::test]
    async fn test_eviction_listener() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let evicted = Arc::new(AtomicBool::new(false));
        let evicted_clone = evicted.clone();
        let store = MokaStore::<String>::builder()
            .max_capacity(1)
            .eviction_listener(move |_, _, _| {
                evicted_clone.store(true, Ordering::SeqCst);
            })
            .build();
        let entry = CachedEntry {
            status: None,
            headers: HeaderMap::new(),
            body: CachedBody::Once("test_body".into()),
            outer_headers: None,
        };
        store.save_entry("key1".to_owned(), entry.clone()).await.unwrap();
        store.save_entry("key2".to_owned(), entry.clone()).await.unwrap();
        
        // Try to get the key to give time to the eviction listener to run.
        for _ in 0..10 {
            store.load_entry(&"key1".to_owned()).await;
            store.load_entry(&"key2".to_owned()).await;
            if evicted.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        assert!(evicted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_weigher_bounds_by_bytes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        fn body_len(entry: &CachedEntry) -> u32 {
            match &entry.body {
                CachedBody::None => 0,
                CachedBody::Once(bytes) => bytes.len() as u32,
                CachedBody::Chunks(chunks) => {
                    chunks.iter().map(|c| c.len()).sum::<usize>() as u32
                }
            }
        }

        let evicted = Arc::new(AtomicBool::new(false));
        let evicted_clone = evicted.clone();
        // Weigh by body bytes; cap total weight so two 9-byte bodies can't coexist.
        let store = MokaStore::<String>::builder()
            .weigher(|_k, entry| body_len(entry))
            .max_capacity(12)
            .eviction_listener(move |_, _, _| {
                evicted_clone.store(true, Ordering::SeqCst);
            })
            .build();
        let entry = CachedEntry {
            status: None,
            headers: HeaderMap::new(),
            body: CachedBody::Once("test_body".into()),
            outer_headers: None, // 9 bytes
        };
        store.save_entry("key1".to_owned(), entry.clone()).await.unwrap();
        store.save_entry("key2".to_owned(), entry.clone()).await.unwrap();

        for _ in 0..10 {
            store.load_entry(&"key1".to_owned()).await;
            store.load_entry(&"key2".to_owned()).await;
            if evicted.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        assert!(evicted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_max_byte_capacity_bounds_total_cached_bytes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let evicted = Arc::new(AtomicBool::new(false));
        let evicted_clone = evicted.clone();
        let store = MokaStore::<String>::builder()
            .max_byte_capacity(16)
            .eviction_listener(move |_, _, _| {
                evicted_clone.store(true, Ordering::SeqCst);
            })
            .build();
        let entry = CachedEntry {
            status: Some(StatusCode::OK),
            headers: HeaderMap::new(),
            body: CachedBody::Once("0123456789".into()),
            outer_headers: None,
        };
        store
            .save_entry("k1".to_owned(), entry.clone())
            .await
            .unwrap();
        store.save_entry("k2".to_owned(), entry).await.unwrap();

        for _ in 0..10 {
            let _ = store.load_entry(&"k1".to_owned()).await;
            let _ = store.load_entry(&"k2".to_owned()).await;
            if evicted.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(evicted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_max_byte_capacity_weighs_outer_headers_set_by_pre_cache_middleware() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use salvo_core::prelude::*;
        use salvo_core::test::TestClient;

        use crate::{Cache, RequestIssuer};

        #[handler]
        async fn large_outer_header(res: &mut Response) {
            res.headers_mut()
                .insert("x-outer-context", "O".repeat(256).parse().unwrap());
        }

        #[handler]
        async fn tiny_inner_body() -> &'static str {
            "1"
        }

        let evicted = Arc::new(AtomicBool::new(false));
        let evicted_clone = evicted.clone();
        // Body is only 1 byte, so two entries would easily fit inside 320 bytes unless
        // `outer_headers` (~271 bytes each) are included in `max_byte_capacity`.
        let store = MokaStore::<String>::builder()
            .max_byte_capacity(320)
            .eviction_listener(move |_, _, _| {
                evicted_clone.store(true, Ordering::SeqCst);
            })
            .build();
        let service = Service::new(
            Router::new()
                .hoop(large_outer_header)
                .hoop(Cache::new(store, RequestIssuer::new()))
                .push(Router::with_path("a").get(tiny_inner_body))
                .push(Router::with_path("b").get(tiny_inner_body)),
        );

        let _ = TestClient::get("http://localhost/a").send(&service).await;
        let _ = TestClient::get("http://localhost/b").send(&service).await;

        for _ in 0..10 {
            let _ = TestClient::get("http://localhost/a").send(&service).await;
            if evicted.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            evicted.load(Ordering::SeqCst),
            "outer_headers must be counted toward max_byte_capacity"
        );

        let byte_store = MokaStore::<String>::with_max_byte_capacity(4096);
        let key = "k".to_owned();
        let entry = CachedEntry {
            status: Some(StatusCode::OK),
            headers: HeaderMap::new(),
            body: CachedBody::Once("ok".into()),
            outer_headers: None,
        };
        byte_store.save_entry(key.clone(), entry).await.unwrap();
        assert!(byte_store.load_entry(&key).await.is_some());
    }
}