#![cfg_attr(test, allow(clippy::unwrap_used))]
//! Response caching middleware for the Salvo web framework.
//!
//! This middleware intercepts HTTP responses and caches them for subsequent
//! requests, reducing server load and improving response times for cacheable
//! content.
//!
//! # What Gets Cached
//!
//! The cache stores the complete response including:
//! - HTTP status code
//! - Response headers
//! - Response body (except for streaming responses)
//!
//! # Key Components
//!
//! - [`CacheIssuer`]: Determines the cache key for each request
//! - [`CacheStore`]: Backend storage for cached responses
//! - [`Cache`]: The middleware handler
//!
//! # Default Implementations
//!
//! - [`RequestIssuer`]: Generates cache keys from the request URI and method
//! - [`MokaStore`]: High-performance concurrent cache backed by [`moka`]
//!
//! # Example
//!
//! ```ignore
//! use std::time::Duration;
//! use salvo_cache::{Cache, MokaStore, RequestIssuer};
//! use salvo_core::prelude::*;
//!
//! let cache = Cache::new(
//!     MokaStore::builder()
//!         .time_to_live(Duration::from_secs(300))  // Cache for 5 minutes
//!         .build(),
//!     RequestIssuer::default(),
//! );
//!
//! let router = Router::new()
//!     .hoop(cache)
//!     .get(my_expensive_handler);
//! ```
//!
//! # Custom Cache Keys
//!
//! Implement [`CacheIssuer`] to customize cache key generation:
//!
//! ```ignore
//! use salvo_cache::CacheIssuer;
//!
//! struct UserBasedIssuer;
//! impl CacheIssuer for UserBasedIssuer {
//!     type Key = String;
//!
//!     async fn issue(&self, req: &mut Request, depot: &Depot) -> Option<Self::Key> {
//!         // Cache per user + canonical normalized path
//!         let user_id = depot.get::<String>("user_id").ok()?;
//!         let path = req.normalized_path()?;
//!         Some(format!("{user_id}:{path}"))
//!     }
//! }
//! ```
//!
//! # Skipping Cache
//!
//! By default, only GET requests are cached. Use the `skipper` method to customize:
//!
//! ```ignore
//! let cache = Cache::new(store, issuer).skipper(|req, _depot| {
//!     req.normalized_path()
//!         .is_none_or(|path| path.starts_with("/api/"))
//! });
//! ```
//!
//! # Concurrent Misses
//!
//! Concurrent misses for the same cache key are coalesced. One request populates
//! the cache, and other in-flight requests reuse the generated cache entry when
//! the response is cacheable. At most [`DEFAULT_MAX_IN_FLIGHT`] distinct cache
//! keys are coalesced at once by default; additional misses bypass coalescing and
//! execute normally until an in-flight slot is released.
//!
//! # Limitations
//!
//! - Streaming responses ([`ResBody::Stream`]) cannot be cached
//! - Error responses are not cached
//! - Range and conditional requests bypass the cache, so the origin handler can apply its range and
//!   precondition semantics to the current request
//! - Cache hits and coalesced requests require the same response headers on entry to the cache,
//!   including the order of repeated values. An inner handler may append to an existing header or
//!   rewrite it with the same value. Set per-request headers after the cache returns when possible
//!   to avoid unnecessary misses.
//! - Responses that enter [`Cache`] with a pre-populated body, an explicit status code, or pending
//!   cookie-jar changes bypass lookup, storage, and miss coalescing so outer per-request state is
//!   neither overwritten by a cached entry nor shared across requests. Apply per-request body
//!   framing, status overrides, or cookie mutations after [`Cache`] returns (or inside the cached
//!   handler when shared) if the response should remain cacheable.
//! - This is application response memoization, not a complete HTTP intermediary cache: retention is
//!   configured by the store, and entries do not implement Age or conditional revalidation.
//!   Requests with `no-cache`, `no-store`, `max-age`, or `min-fresh` bypass both lookup and
//!   storage, including miss coalescing. Freshness directives bypass conservatively because HTTP
//!   response age is unknown. Legacy `Pragma: no-cache` also bypasses. Other HTTP cache directives
//!   do not override store policy.
//!
//! Read more: <https://salvo.rs>
#![doc(html_favicon_url = "https://salvo.rs/favicon-32x32.png")]
#![doc(html_logo_url = "https://salvo.rs/images/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::borrow::{Borrow, Cow};
use std::collections::{HashMap, VecDeque};
use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter, Write};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use salvo_core::handler::Skipper;
use salvo_core::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_RANGE, COOKIE, HeaderName, HeaderValue, IF_MATCH,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, IF_UNMODIFIED_SINCE, RANGE, SET_COOKIE, VARY,
};
use salvo_core::http::{BufferedBody, HeaderMap, ResBody, StatusCode};
use salvo_core::{Depot, Error, FlowCtrl, Handler, Request, Response, async_trait, cfg_feature};
use tokio::sync::Notify;

mod skipper;
pub use skipper::MethodSkipper;

cfg_feature! {
    #![feature = "moka-store"]

    pub mod moka_store;
    pub use moka_store::{MokaStore};
}

/// Issues a cache key for a request, deciding whether the request should be cached.
pub trait CacheIssuer: Send + Sync + 'static {
    /// The key type used to identify a cached entry.
    type Key: Hash + Eq + Send + Sync + 'static;
    /// Issue a key for the request. If it returns `None`, the request will not be cached.
    fn issue(
        &self,
        req: &mut Request,
        depot: &Depot,
    ) -> impl Future<Output = Option<Self::Key>> + Send;

    /// Returns `true` when keys produced by this issuer incorporate user-, session-,
    /// or credential-identifying context suitable for [`Cache::cache_private`].
    ///
    /// Custom [`CacheIssuer`] implementations default to `true`; [`RequestIssuer`]
    /// returns `false` unless at least one header was added via
    /// [`RequestIssuer::with_vary_header`].
    fn is_private_scoped(&self) -> bool {
        true
    }
}
impl<F, K> CacheIssuer for F
where
    F: Fn(&mut Request, &Depot) -> Option<K> + Send + Sync + 'static,
    K: Hash + Eq + Send + Sync + 'static,
{
    type Key = K;
    async fn issue(&self, req: &mut Request, depot: &Depot) -> Option<Self::Key> {
        self(req, depot)
    }
}

/// Identify cacheable requests by their URI.
///
/// # Caveats
///
/// The generated key is derived only from the request's scheme, authority,
/// path, query, and (optionally) method. It does **not** include content
/// negotiation headers such as `Accept-Encoding` or `Accept`. If the cached
/// responses vary by those headers — for example when a compression middleware
/// also runs — a client may receive a representation encoded for a different
/// request (e.g. a `gzip` body without `Accept-Encoding: gzip`).
///
/// The cache stores the response produced by the handlers *inside* it (`hoop`s
/// run outer-to-inner and the entry is captured on the way back out), so the
/// negotiating middleware must run **outside** the cache — added to the router
/// *before* the cache hoop — so it re-negotiates on every request, including
/// cache hits. Alternatively, use a custom [`CacheIssuer`] that folds the
/// relevant headers into the key.
///
/// Note that a `Vary` response header is **not** a fix here: the store never
/// evaluates `Vary` at lookup time, so a `Vary` response is never cached (in
/// either `cache_private` mode) — it would otherwise be replayed under the same
/// key regardless of the request's negotiation headers. Fold the relevant headers
/// into a custom [`CacheIssuer`] key instead.
#[derive(Clone, Debug)]
pub struct RequestIssuer {
    use_scheme: bool,
    use_authority: bool,
    use_path: bool,
    normalize_path: bool,
    use_query: bool,
    use_method: bool,
    vary_headers: Vec<HeaderName>,
}
impl Default for RequestIssuer {
    fn default() -> Self {
        Self::new()
    }
}
impl RequestIssuer {
    /// Create a new `RequestIssuer`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            use_scheme: true,
            use_authority: true,
            use_path: true,
            normalize_path: false,
            use_query: true,
            use_method: true,
            vary_headers: Vec::new(),
        }
    }
    /// Whether to use the request's URI scheme when generating the key.
    #[must_use]
    pub fn use_scheme(mut self, value: bool) -> Self {
        self.use_scheme = value;
        self
    }
    /// Whether to isolate keys by authority.
    ///
    /// Origin-form requests without a URI authority use one valid `Host` header instead.
    /// Missing, repeated, or invalid Host values disable caching when this option is enabled,
    /// and so does a `Host` header that differs from the URI authority.
    /// Disabling this option makes host isolation the application's responsibility.
    #[must_use]
    pub fn use_authority(mut self, value: bool) -> Self {
        self.use_authority = value;
        self
    }
    /// Whether to use the request's URI path when generating the key.
    #[must_use]
    pub fn use_path(mut self, value: bool) -> Self {
        self.use_path = value;
        self
    }
    /// Whether to canonicalize the URI path into a collision-free decoded segment sequence
    /// when generating the cache key.
    ///
    /// Defaults to `false` (keying on the raw `req.uri().path()`).
    ///
    /// When enabled (`true`), redundant slashes (`//`), `.` / `..` dot-segments, and
    /// percent-encoded characters are canonicalized into length-prefixed decoded segments
    /// while preserving encoded segment boundaries (so `/items/%2F` and `/items/%252F`
    /// never collide) and trailing-slash distinctions (`/dir` vs `/dir/`), and declining
    /// caching (`None`) on paths containing `\`, NUL bytes, or invalid UTF-8 percent-escapes.
    #[must_use]
    pub fn normalize_path(mut self, value: bool) -> Self {
        self.normalize_path = value;
        self
    }
    /// Whether to use the request's URI query when generating the key.
    #[must_use]
    pub fn use_query(mut self, value: bool) -> Self {
        self.use_query = value;
        self
    }
    /// Whether to use the request method when generating the key.
    #[must_use]
    pub fn use_method(mut self, value: bool) -> Self {
        self.use_method = value;
        self
    }

    /// Include all values of `header` in the generated cache key so representations are
    /// isolated per header value (for example `Authorization`, `Cookie`, or a tenant header
    /// when [`Cache::cache_private`] is enabled).
    #[must_use]
    pub fn with_vary_header(mut self, header: HeaderName) -> Self {
        if !self.vary_headers.contains(&header) {
            self.vary_headers.push(header);
        }
        self
    }

    /// Include all values of each header in `headers` in the generated cache key.
    #[must_use]
    pub fn with_vary_headers<I>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = HeaderName>,
    {
        for header in headers {
            if !self.vary_headers.contains(&header) {
                self.vary_headers.push(header);
            }
        }
        self
    }

    /// Returns `true` if at least one request header was added via [`Self::with_vary_header`]
    /// or [`Self::with_vary_headers`].
    #[must_use]
    pub fn has_vary_headers(&self) -> bool {
        !self.vary_headers.is_empty()
    }
}

impl CacheIssuer for RequestIssuer {
    type Key = String;
    async fn issue(&self, req: &mut Request, _depot: &Depot) -> Option<Self::Key> {
        // Prefix every component with its byte length. Neither methods nor URI
        // components are safe to concatenate with an unescaped delimiter.
        fn push_component(key: &mut String, value: &str) {
            let _ = write!(key, "{}:{value}", value.len());
        }

        let mut key = String::with_capacity(req.uri().path().len() + 16);
        if self.use_scheme {
            let scheme = if req.has_explicit_scheme() {
                // An absolute-form target may name another scheme than the
                // listener's transport scheme. Handlers can observe either, so
                // decline caching rather than poisoning the other scheme's key.
                if req
                    .uri()
                    .scheme()
                    .is_some_and(|uri_scheme| uri_scheme != req.scheme())
                {
                    return None;
                }
                req.scheme().as_str()
            } else {
                req.uri().scheme_str().unwrap_or(req.scheme().as_str())
            };
            push_component(&mut key, scheme);
        }
        if self.use_authority {
            let authority = if let Some(authority) = req.uri().authority() {
                // An absolute-form target may name another authority than
                // the Host header. Handlers can read either one, so such a
                // response must not be stored under either key.
                let mut hosts = req.headers().get_all(salvo_core::http::header::HOST).iter();
                if let Some(host) = hosts.next()
                    && (hosts.next().is_some()
                        || !host
                            .as_bytes()
                            .eq_ignore_ascii_case(authority.as_str().as_bytes()))
                {
                    return None;
                }
                authority.clone()
            } else {
                let mut hosts = req.headers().get_all(salvo_core::http::header::HOST).iter();
                let host = hosts.next()?;
                if hosts.next().is_some() {
                    return None;
                }
                let host = host.to_str().ok()?;
                if host.contains('@') {
                    return None;
                }
                host.parse::<salvo_core::http::uri::Authority>().ok()?
            };
            let normalized_authority = authority.as_str().to_ascii_lowercase();
            push_component(&mut key, &normalized_authority);
        }
        if self.use_path {
            if self.normalize_path {
                let raw_path = req.uri().path();
                if raw_path.contains('\\') || raw_path.contains('\0') {
                    return None;
                }
                let mut segments: Vec<Cow<'_, str>> = Vec::new();
                for raw_seg in raw_path.split('/') {
                    if raw_seg.is_empty() {
                        continue;
                    }
                    let decoded = percent_decode_path_segment(raw_seg)?;
                    match decoded.as_ref() {
                        "." => {}
                        ".." => {
                            let _ = segments.pop();
                        }
                        _ => segments.push(decoded),
                    }
                }
                // Match `PathState::parse`'s `end_slash = path.ends_with('/')` so
                // wildcard routes like `/files/{**rest}` keep `/files/a/.` (`rest = "a"`)
                // distinct from `/files/a/` (`rest = "a/"`).
                let has_trailing_slash = raw_path.ends_with('/');
                push_component(&mut key, if has_trailing_slash { "/" } else { "" });
                let _ = write!(key, "{}:", segments.len());
                for seg in &segments {
                    push_component(&mut key, seg);
                }
            } else {
                push_component(&mut key, req.uri().path());
            }
        }
        if self.use_query
            && let Some(query) = req.uri().query()
        {
            push_component(&mut key, query);
        }
        if self.use_method {
            push_component(&mut key, req.method().as_str());
        }
        if !self.vary_headers.is_empty() {
            let _ = write!(key, "{}:", self.vary_headers.len());
            for header_name in &self.vary_headers {
                push_component(&mut key, header_name.as_str());
                let values: Vec<&[u8]> = req
                    .headers()
                    .get_all(header_name)
                    .iter()
                    .map(HeaderValue::as_bytes)
                    .collect();
                let _ = write!(key, "{}:", values.len());
                for val_bytes in values {
                    let _ = write!(key, "{}:", val_bytes.len());
                    for &b in val_bytes {
                        let _ = write!(key, "{b:02x}");
                    }
                }
            }
        }
        Some(key)
    }

    fn is_private_scoped(&self) -> bool {
        self.has_vary_headers()
    }
}

fn percent_decode_path_segment(raw: &str) -> Option<Cow<'_, str>> {
    if !raw.contains('%') {
        return (!raw.contains('\0')).then_some(Cow::Borrowed(raw));
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[idx + 1] as char).to_digit(16)?;
            let lo = (bytes[idx + 2] as char).to_digit(16)?;
            let decoded = ((hi << 4) | lo) as u8;
            if decoded == 0 {
                return None;
            }
            out.push(decoded);
            idx += 3;
        } else {
            if bytes[idx] == 0 {
                return None;
            }
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok().map(Cow::Owned)
}

/// Store cache.
pub trait CacheStore: Send + Sync + 'static {
    /// Error type for CacheStore.
    type Error: StdError + Sync + Send + 'static;
    /// Key
    type Key: Hash + Eq + Send + Clone + 'static;
    /// Get the cache item from the store.
    fn load_entry<Q>(&self, key: &Q) -> impl Future<Output = Option<CachedEntry>> + Send
    where
        Self::Key: Borrow<Q>,
        Q: Hash + Eq + Sync;
    /// Save the cache item to the store.
    fn save_entry(
        &self,
        key: Self::Key,
        data: CachedEntry,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

fn mutex_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Default maximum number of distinct cache keys tracked for concurrent miss coalescing.
pub const DEFAULT_MAX_IN_FLIGHT: usize = 1024;
const MAX_IN_FLIGHT_SHARDS: usize = 16;

struct InFlightShard<K> {
    entries: HashMap<K, Arc<Flight>>,
    uncoalesced: VecDeque<(K, std::sync::Weak<Flight>)>,
    capacity: usize,
}

struct InFlight<K> {
    shards: Vec<Mutex<InFlightShard<K>>>,
    hasher: std::collections::hash_map::RandomState,
    max_entries: usize,
}

impl<K> InFlight<K> {
    fn new(max_entries: usize) -> Self {
        let shard_count = if max_entries == 0 {
            0
        } else {
            max_entries.min(MAX_IN_FLIGHT_SHARDS)
        };
        let mut shards = Vec::with_capacity(shard_count);
        if let Some(base) = max_entries.checked_div(shard_count) {
            let rem = max_entries % shard_count;
            for idx in 0..shard_count {
                let capacity = base + usize::from(idx < rem);
                shards.push(Mutex::new(InFlightShard {
                    entries: HashMap::new(),
                    uncoalesced: VecDeque::new(),
                    capacity,
                }));
            }
        }
        Self {
            shards,
            hasher: std::collections::hash_map::RandomState::new(),
            max_entries,
        }
    }

    fn shard_for(&self, key: &K) -> &Mutex<InFlightShard<K>>
    where
        K: Hash,
    {
        use std::hash::BuildHasher;
        let hash = self.hasher.hash_one(key) as usize;
        &self.shards[hash % self.shards.len()]
    }
}

impl<K> Default for InFlight<K> {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_IN_FLIGHT)
    }
}

impl<K> InFlight<K>
where
    K: Hash + Eq + Clone,
{
    fn enter(self: &Arc<Self>, key: K) -> FlightPermit<K> {
        if self.max_entries == 0 {
            return FlightPermit::Bypass;
        }
        let mut shard = mutex_lock(self.shard_for(&key));
        if let Some(flight) = shard.entries.get(&key) {
            flight.mark_coalesced();
            return FlightPermit::Follower(flight.clone());
        }
        if shard.entries.len() >= shard.capacity {
            // Evict the oldest uncoalesced (0-follower) flight so floods of unique
            // random uncached query strings cannot permanently starve singleflight
            // stampede protection for hot keys. Flights actively coalescing waiters
            // remain pinned in the table.
            while let Some((old_key, weak_flight)) = shard.uncoalesced.pop_front() {
                if let Some(old_flight) = weak_flight.upgrade()
                    && !old_flight.is_coalesced()
                    && shard
                        .entries
                        .get(&old_key)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &old_flight))
                {
                    shard.entries.remove(&old_key);
                    break;
                }
            }
            if shard.entries.len() >= shard.capacity {
                return FlightPermit::Bypass;
            }
        }

        // A slow leader at the front can hide arbitrarily many completed flights.
        // Compact the whole FIFO occasionally, preserving the order of live flights.
        if shard.uncoalesced.len() >= shard.capacity.saturating_mul(2) {
            let InFlightShard {
                entries,
                uncoalesced,
                ..
            } = &mut *shard;
            uncoalesced.retain(|(key, weak)| {
                entries.get(key).is_some_and(|current| {
                    !current.is_coalesced() && std::ptr::eq(Arc::as_ptr(current), weak.as_ptr())
                })
            });
        }

        let flight = Arc::new(Flight::default());
        shard
            .uncoalesced
            .push_back((key.clone(), Arc::downgrade(&flight)));
        shard.entries.insert(key.clone(), flight.clone());
        FlightPermit::Leader(FlightGuard {
            key: Some(key),
            flight,
            in_flight: self.clone(),
        })
    }
}

impl<K> InFlight<K>
where
    K: Hash + Eq,
{
    fn remove(&self, key: &K, flight: &Arc<Flight>) {
        if self.max_entries == 0 {
            return;
        }
        let mut shard = mutex_lock(self.shard_for(key));
        if shard
            .entries
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
        {
            shard.entries.remove(key);
        }
    }
}

enum FlightPermit<K>
where
    K: Hash + Eq,
{
    Leader(FlightGuard<K>),
    Follower(Arc<Flight>),
    Bypass,
}

struct FlightGuard<K>
where
    K: Hash + Eq,
{
    key: Option<K>,
    flight: Arc<Flight>,
    in_flight: Arc<InFlight<K>>,
}

impl<K> FlightGuard<K>
where
    K: Hash + Eq,
{
    fn finish(mut self, outcome: FlightOutcome, entry: Option<CachedEntry>) {
        self.complete(outcome, entry);
    }

    fn complete(&mut self, outcome: FlightOutcome, entry: Option<CachedEntry>) {
        if let Some(key) = self.key.take() {
            // Remove the completed flight before waking waiters so re-entering
            // followers elect at most one fresh leader instead of re-attaching.
            self.in_flight.remove(&key, &self.flight);
            self.flight.finish(outcome, entry);
        }
    }
}

impl<K> Drop for FlightGuard<K>
where
    K: Hash + Eq,
{
    fn drop(&mut self) {
        self.complete(FlightOutcome::Cancelled, None);
    }
}

#[derive(Default)]
struct Flight {
    state: Mutex<FlightState>,
    notify: Notify,
    coalesced: std::sync::atomic::AtomicBool,
}

#[derive(Clone, Copy)]
enum FlightOutcome {
    Finished,
    ServerError,
    Cancelled,
}

#[derive(Default)]
struct FlightState {
    outcome: Option<FlightOutcome>,
    entry: Option<CachedEntry>,
}

impl Flight {
    fn mark_coalesced(&self) {
        self.coalesced
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn is_coalesced(&self) -> bool {
        self.coalesced.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn wait(&self) -> FlightOutcome {
        loop {
            let notified = self.notify.notified();
            if let Some(outcome) = mutex_lock(&self.state).outcome {
                return outcome;
            }
            notified.await;
        }
    }

    fn finish(&self, outcome: FlightOutcome, entry: Option<CachedEntry>) {
        *mutex_lock(&self.state) = FlightState {
            outcome: Some(outcome),
            entry,
        };
        self.notify.notify_waiters();
    }

    fn entry(&self) -> Option<CachedEntry> {
        mutex_lock(&self.state).entry.clone()
    }
}

/// `CachedBody` is used to save the response body to `CacheStore`.
///
/// [`ResBody`] has a Stream type, which is not `Send + Sync`, so we need to convert it to
/// `CachedBody`. If the response's body is [`ResBody::Stream`], it will not be cached.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum CachedBody {
    /// No body.
    None,
    /// Single bytes body.
    Once(Bytes),
    /// Chunks body.
    Chunks(VecDeque<Bytes>),
}
impl CachedBody {
    /// Returns the total byte length of the buffered response body.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Once(bytes) => bytes.len(),
            Self::Chunks(chunks) => chunks
                .iter()
                .fold(0usize, |acc, chunk| acc.saturating_add(chunk.len())),
        }
    }
}
impl TryFrom<&ResBody> for CachedBody {
    type Error = Error;
    fn try_from(body: &ResBody) -> Result<Self, Self::Error> {
        match body.as_buffered() {
            Some(BufferedBody::None) => Ok(Self::None),
            Some(BufferedBody::Once(bytes)) => Ok(Self::Once(bytes.to_owned())),
            Some(BufferedBody::Chunks(chunks)) => {
                if chunks.len() <= 1 {
                    return Ok(Self::Once(chunks.front().cloned().unwrap_or_default()));
                }
                // Bound the extra insertion-time allocation. Small fragmented
                // bodies are compacted once instead of cloning a descriptor
                // array on every hit; large responses keep shared chunks.
                const MAX_COMPACT_BYTES: usize = 64 * 1024;
                let len = chunks.iter().try_fold(0usize, |len, chunk| {
                    len.checked_add(chunk.len())
                        .filter(|len| *len <= MAX_COMPACT_BYTES)
                });
                let Some(len) = len else {
                    return Ok(Self::Chunks(chunks.clone()));
                };
                let mut bytes = Vec::with_capacity(len);
                for chunk in chunks {
                    bytes.extend_from_slice(chunk);
                }
                Ok(Self::Once(Bytes::from(bytes)))
            }
            None => Err(Error::other("unsupported body type")),
        }
    }
}
impl From<CachedBody> for ResBody {
    fn from(body: CachedBody) -> Self {
        match body {
            CachedBody::None => Self::None,
            CachedBody::Once(bytes) => Self::Once(bytes),
            CachedBody::Chunks(chunks) => Self::Chunks(chunks),
        }
    }
}

/// Cached entry which will be stored in the cache store.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CachedEntry {
    /// Response status.
    pub status: Option<StatusCode>,
    /// Response headers.
    pub headers: HeaderMap,
    /// Response body.
    ///
    /// *Notice: If the response's body is streaming, it will be ignored and not cached.
    pub body: CachedBody,
    // Preconditions for headers whose ownership cannot be inferred from a value diff.
    // None denotes a manually constructed entry without provenance.
    outer_headers: Option<Arc<HeaderMap>>,
    // True when admitted under `cache_private(true)` or derived from private request/response
    // signals (`Authorization`, `Cookie`, `Set-Cookie`, or `Cache-Control: private`).
    private_data: bool,
    // True when admitted by a `Cache` enforcing `require_private_scope(true)`
    // (`Cache::new_private`), forming a logical namespace disjoint from `Cache::new`.
    private_scoped: bool,
}
impl CachedEntry {
    /// Create a new `CachedEntry` without outer-header provenance.
    ///
    /// Such entries conservatively bypass cache reuse until their saved context is
    /// restored with [`Self::with_outer_header_context`]. Stores should preserve entries
    /// they receive (for example by cloning), or persist [`Self::outer_header_context`],
    /// [`Self::has_private_data`], and [`Self::is_private_scoped`] alongside status,
    /// headers, and body.
    pub fn new(status: Option<StatusCode>, headers: HeaderMap, body: CachedBody) -> Self {
        let private_data = response_has_private_cache_headers(&headers);
        Self {
            status,
            headers,
            body,
            outer_headers: None,
            private_data,
            private_scoped: false,
        }
    }

    /// Get the response status.
    pub fn status(&self) -> Option<StatusCode> {
        self.status
    }

    /// Get the response headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Get the response body.
    ///
    /// *Notice: If the response's body is streaming, it will be ignored and not cached.
    pub fn body(&self) -> &CachedBody {
        &self.body
    }

    /// Complete response headers on entry to the cache, including any names later
    /// modified by the handler. Stores must preserve these when reconstructing entries.
    pub fn outer_header_context(&self) -> Option<&HeaderMap> {
        self.outer_headers.as_deref()
    }

    /// Restore the header context previously obtained from [`Self::outer_header_context`].
    ///
    /// Use the exact saved context; inventing or omitting header values can make an
    /// entry unsafe to replay after outer middleware changes its response headers.
    /// Discard older persisted entries that omitted modified names from this context.
    #[must_use]
    pub fn with_outer_header_context(mut self, context: HeaderMap) -> Self {
        self.private_data |= response_has_private_cache_headers(&context);
        self.outer_headers = Some(Arc::new(context));
        self
    }

    /// Returns `true` if this entry was admitted under private caching or derived from
    /// private request/response signals (`Authorization`, `Cookie`, `Set-Cookie`, or
    /// `Cache-Control: private`).
    #[must_use]
    pub fn has_private_data(&self) -> bool {
        self.private_data
            || response_has_private_cache_headers(&self.headers)
            || self
                .outer_headers
                .as_deref()
                .is_some_and(response_has_private_cache_headers)
    }

    /// Marks whether this entry contains private or authenticated response data.
    ///
    /// Entries whose [`Self::headers`] or [`Self::outer_header_context`] contain
    /// `Set-Cookie` or `Cache-Control: private` remain marked private even if `false` is
    /// passed.
    #[must_use]
    pub fn with_private_data(mut self, private_data: bool) -> Self {
        self.private_data = private_data
            || response_has_private_cache_headers(&self.headers)
            || self
                .outer_headers
                .as_deref()
                .is_some_and(response_has_private_cache_headers);
        self
    }

    /// Returns `true` if this entry belongs to the isolated [`Cache::new_private`] /
    /// [`Cache::require_private_scope`] namespace.
    #[must_use]
    pub fn is_private_scoped(&self) -> bool {
        self.private_scoped
    }

    /// Marks whether this entry belongs to the isolated [`Cache::new_private`] /
    /// [`Cache::require_private_scope`] namespace.
    #[must_use]
    pub fn with_private_scope(mut self, private_scoped: bool) -> Self {
        self.private_scoped = private_scoped;
        self
    }

    fn matches_outer_headers(&self, current: &HeaderMap) -> bool {
        self.outer_headers.as_deref() == Some(current)
    }

    fn is_replayable(
        &self,
        current_outer: &HeaderMap,
        allow_private: bool,
        require_private_scope: bool,
    ) -> bool {
        self.matches_outer_headers(current_outer)
            && self.private_scoped == require_private_scope
            && (allow_private || !self.has_private_data())
    }
}

/// Cache middleware.
///
/// # Example
///
/// ```
/// # #[cfg(feature = "moka-store")]
/// # {
/// use std::time::Duration;
///
/// use salvo_cache::{Cache, MokaStore, RequestIssuer};
/// use salvo_core::Router;
///
/// let cache = Cache::new(
///     MokaStore::builder()
///         .time_to_live(Duration::from_secs(60))
///         .build(),
///     RequestIssuer::default(),
/// );
/// let router = Router::new().hoop(cache);
/// # let _ = router;
/// # }
/// ```
#[non_exhaustive]
pub struct Cache<S, I>
where
    S: CacheStore,
{
    /// Cache store.
    pub store: S,
    /// Cache issuer.
    pub issuer: I,
    /// Skipper.
    pub skipper: Box<dyn Skipper>,
    cache_private: bool,
    require_private_scope: bool,
    warned_unscoped_private: AtomicBool,
    max_body_bytes: Option<usize>,
    in_flight: Arc<InFlight<S::Key>>,
}
impl<S, I> Debug for Cache<S, I>
where
    S: CacheStore + Debug,
    I: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cache")
            .field("store", &self.store)
            .field("issuer", &self.issuer)
            .field("cache_private", &self.cache_private)
            .field("require_private_scope", &self.require_private_scope)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish()
    }
}

impl<S, I> Cache<S, I>
where
    S: CacheStore,
{
    /// Create a new `Cache`.
    #[inline]
    #[must_use]
    pub fn new(store: S, issuer: I) -> Self {
        let skipper = MethodSkipper::new().skip_all().skip_get(false);
        Self {
            store,
            issuer,
            skipper: Box::new(skipper),
            cache_private: false,
            require_private_scope: false,
            warned_unscoped_private: AtomicBool::new(false),
            max_body_bytes: None,
            in_flight: Arc::new(InFlight::default()),
        }
    }

    /// Creates a `Cache` configured for user- or credential-scoped private caching
    /// (`cache_private(true)` + [`Self::require_private_scope`]`(true)`).
    ///
    /// Unlike calling `.cache_private(true)` on [`Self::new`]:
    /// - If paired with an unscoped [`RequestIssuer`] (where [`CacheIssuer::is_private_scoped`] is
    ///   `false`), `new_private` fails closed by completely bypassing cache lookup, concurrent miss
    ///   coalescing, and storage for all requests (including anonymous requests).
    /// - Entries stored by `new_private` live in a dedicated private-scoped namespace
    ///   ([`CachedEntry::is_private_scoped`]), so migrating a shared or persistent [`CacheStore`]
    ///   from a legacy unscoped `.cache_private(true)` configuration will never replay pre-existing
    ///   entries (even authenticated responses that omitted `Set-Cookie` and `Cache-Control:
    ///   private`) to anonymous or other users.
    #[inline]
    #[must_use]
    pub fn new_private(store: S, issuer: I) -> Self {
        Self::new(store, issuer)
            .cache_private(true)
            .require_private_scope(true)
    }
    /// Sets skipper and returns a new `Cache`.
    #[inline]
    #[must_use]
    pub fn skipper(mut self, skipper: impl Skipper) -> Self {
        self.skipper = Box::new(skipper);
        self
    }

    /// Allow caching requests or responses that contain private-user cache signals.
    ///
    /// By default, requests with `Authorization` or `Cookie`, and responses with a
    /// `Set-Cookie` header or `Cache-Control: private`, are not cached. Enabling this
    /// lifts those privacy restrictions. Responses with pending cookie jar changes,
    /// `Vary`, or `Cache-Control: no-store`/`no-cache` are never cached. Range requests
    /// and partial responses are also excluded regardless of this setting.
    ///
    /// # Security Warning
    ///
    /// **Never** enable `cache_private(true)` on a shared store (such as [`MokaStore`])
    /// while using [`RequestIssuer`] alone! Because `RequestIssuer` keys entries only by
    /// request URI and method, enabling `cache_private(true)` without isolating keys per
    /// authenticated user/session will replay one user's private response (or raw
    /// `Set-Cookie` headers) to other users requesting the same URL. Always pair
    /// `cache_private(true)` with a custom user- or session-scoped [`CacheIssuer`].
    #[inline]
    #[must_use]
    pub fn cache_private(mut self, cache_private: bool) -> Self {
        self.cache_private = cache_private;
        self
    }

    /// Requires [`CacheIssuer::is_private_scoped`] to return `true` before reading from,
    /// coalescing, or writing to the cache store, and isolates entries in a private-scoped
    /// namespace ([`CachedEntry::is_private_scoped`]).
    ///
    /// When enabled (`true`), pairing the cache with an unscoped [`RequestIssuer`] fails
    /// closed by completely bypassing cache lookup, miss coalescing, and storage for all
    /// requests (and logging a warning once) instead of risking cross-user or legacy-entry
    /// replay. Prefer [`Self::new_private`], which enables this guard automatically.
    #[inline]
    #[must_use]
    pub fn require_private_scope(mut self, require: bool) -> Self {
        self.require_private_scope = require;
        self
    }

    /// Sets an upper bound (in bytes) on individual buffered response bodies admitted into
    /// the cache.
    ///
    /// Responses whose buffered body exceeds `max_body_bytes` are still served normally to
    /// the caller (and do not fail the request), but are skipped by the cache store so
    /// oversized payloads cannot exhaust in-memory cache capacity. Pair with
    /// [`moka_store::Builder::max_byte_capacity`] to bound aggregate store memory as well.
    #[inline]
    #[must_use]
    pub fn max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = Some(max_body_bytes);
        self
    }

    /// Sets the maximum number of distinct cache keys tracked for concurrent miss coalescing.
    ///
    /// When this limit is reached, misses for new keys bypass coalescing and execute normally.
    /// Existing in-flight keys can still be followed. Set to `0` to disable miss coalescing.
    #[inline]
    #[must_use]
    pub fn max_in_flight(mut self, max_in_flight: usize) -> Self {
        self.in_flight = Arc::new(InFlight::new(max_in_flight));
        self
    }
}

fn response_is_server_error(res: &Response) -> bool {
    let effective_status = res.status_code.unwrap_or(match &res.body {
        ResBody::None => StatusCode::NOT_FOUND,
        ResBody::Error(err) => err.code,
        _ => StatusCode::OK,
    });
    effective_status.is_server_error()
}

#[derive(Clone, Copy)]
struct CacheAdmissionPolicy {
    cache_private: bool,
    require_private_scope: bool,
    max_body_bytes: Option<usize>,
}

async fn call_next_and_cache<S>(
    store: &S,
    key: S::Key,
    policy: CacheAdmissionPolicy,
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) -> (FlightOutcome, Option<CachedEntry>)
where
    S: CacheStore,
{
    // A changed header can still contain outer values if the handler appended
    // to it. Keep the entire snapshot as a precondition for replay.
    let headers_before = res.headers().clone();
    let request_is_private = request_has_private_cache_headers(req);
    if !policy.cache_private && request_is_private {
        ctrl.call_next(req, depot, res).await;
        return (FlightOutcome::Finished, None);
    }
    ctrl.call_next(req, depot, res).await;
    if ctrl.is_ceased() {
        // Finish the flight without publishing a response to its waiters.
        return (FlightOutcome::Finished, None);
    }
    if response_is_server_error(res) {
        return (FlightOutcome::ServerError, None);
    }
    let Some(cached_data) = cached_response_with_limit(
        res,
        headers_before,
        policy.cache_private,
        policy.max_body_bytes,
    )
    .map(|entry| {
        entry
            .with_private_data(policy.cache_private || request_is_private)
            .with_private_scope(policy.require_private_scope)
    }) else {
        return (FlightOutcome::Finished, None);
    };
    if let Err(e) = store.save_entry(key, cached_data.clone()).await {
        tracing::error!(error = ?e, "cache failed");
    }
    (FlightOutcome::Finished, Some(cached_data))
}

#[cfg(test)]
fn cached_response(
    res: &Response,
    headers_before: HeaderMap,
    cache_private: bool,
) -> Option<CachedEntry> {
    cached_response_with_limit(res, headers_before, cache_private, None)
}

fn cached_response_with_limit(
    res: &Response,
    headers_before: HeaderMap,
    cache_private: bool,
    max_body_bytes: Option<usize>,
) -> Option<CachedEntry> {
    // Cookie jar changes are serialized into headers only after middleware returns.
    // Entries cannot replay the jar, so skip these responses even in private mode.
    if res.body.is_stream() || res.body.is_error() || res.has_cookie_changes() {
        return None;
    }
    if let Some(max_bytes) = max_body_bytes {
        let exceeds = match res.body.as_buffered() {
            Some(BufferedBody::None) => false,
            Some(BufferedBody::Once(bytes)) => bytes.len() > max_bytes,
            Some(BufferedBody::Chunks(chunks)) => chunks
                .iter()
                .try_fold(0usize, |acc, chunk| {
                    acc.checked_add(chunk.len()).filter(|&len| len <= max_bytes)
                })
                .is_none(),
            None => true,
        };
        if exceeds {
            return None;
        }
    }
    // Only cache successful responses. Use the *effective* status: a missing
    // status code is sent as `200 OK` when a body is present but as `404` when
    // the body is `None` (mirrors `Response::into_hyper`). Caching error or
    // redirect statuses (e.g. a transient `500`, an auth-dependent `401`/`403`,
    // or an empty unmatched `404`) would replay them to every client for the
    // whole TTL.
    let effective_status = res.status_code.unwrap_or(if res.body.is_none() {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    });
    // The cache stores complete representations and does not assemble byte ranges.
    if !effective_status.is_success() || effective_status == StatusCode::PARTIAL_CONTENT {
        return None;
    }
    // `no-store`/`no-cache` forbid storing or reusing without revalidation in
    // *any* cache, so they apply even in private-cache mode.
    if response_disallows_caching(res.headers()) {
        return None;
    }
    if !cache_private && response_has_private_cache_headers(res.headers()) {
        return None;
    }
    // The entry can only record headers still present on the response, so a
    // header the handler *removed* (one set by an outer middleware before the
    // cache, now gone) cannot be represented. Replaying such an entry on a hit
    // would leave the stale outer header in place, making hits differ from the
    // cached miss. Skip caching instead of serving an inconsistent response.
    if headers_before
        .keys()
        .any(|name| !res.headers().contains_key(name))
    {
        return None;
    }
    let headers = handler_response_headers(&headers_before, res.headers());
    let body = match TryInto::<CachedBody>::try_into(&res.body) {
        Ok(body) => body,
        Err(e) => {
            tracing::debug!(error = ?e, "skipping unbuffered response body in cache");
            return None;
        }
    };
    Some(CachedEntry::new(res.status_code, headers, body).with_outer_header_context(headers_before))
}

/// Headers the inner handler contributed, i.e. names whose values changed
/// between `before` (set by outer middleware) and `after` (the final response).
/// Headers left untouched by the handler are excluded so the cache does not
/// replay a stale per-request value over the fresh one on later hits.
fn handler_response_headers(before: &HeaderMap, after: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in after.keys() {
        if !after.get_all(name).iter().eq(before.get_all(name).iter()) {
            for value in after.get_all(name) {
                headers.append(name.clone(), value.clone());
            }
        }
    }
    headers
}

fn request_has_private_cache_headers(req: &Request) -> bool {
    req.headers().contains_key(AUTHORIZATION) || req.headers().contains_key(COOKIE)
}

fn response_has_prepopulated_state(res: &Response) -> bool {
    !res.body.is_none() || res.status_code.is_some() || res.has_cookie_changes()
}

fn request_disallows_reuse(req: &Request) -> bool {
    ["no-cache", "no-store", "max-age", "min-fresh"]
        .into_iter()
        .any(|directive| cache_control_contains(req.headers(), directive))
        || req
            .headers()
            .get_all(salvo_core::http::header::PRAGMA)
            .iter()
            .any(|value| {
                value
                    .as_bytes()
                    .split(|byte| *byte == b',')
                    .any(|part| part.trim_ascii().eq_ignore_ascii_case(b"no-cache"))
            })
}

fn response_has_private_cache_headers(headers: &HeaderMap) -> bool {
    headers.contains_key(SET_COOKIE) || cache_control_contains(headers, "private")
}

/// Directives/headers that forbid caching regardless of whether this is a shared
/// or private cache. `no-store` bans storing the response anywhere; `no-cache`
/// requires revalidation before reuse, which this middleware does not perform, so
/// both are treated as non-cacheable rather than served blindly.
///
/// `Vary` is also handled here: this middleware never folds the varied request
/// headers into the cache key, so it cannot tell two representations apart. Caching
/// a `Vary` response (even in private mode) would replay one client's representation
/// (e.g. a `gzip` body, or a specific `Accept-Language`) to clients that negotiated
/// differently, so such responses are not cached at all.
fn response_disallows_caching(headers: &HeaderMap) -> bool {
    cache_control_contains(headers, "no-store")
        || cache_control_contains(headers, "no-cache")
        || headers.contains_key(VARY)
        || headers.contains_key(CONTENT_RANGE)
}

fn cache_control_contains(headers: &HeaderMap, directive: &str) -> bool {
    headers.get_all(CACHE_CONTROL).iter().any(|value| {
        // Quoted extension values may contain commas, escapes and opaque
        // obs-text bytes. Scan the original field instead of requiring ASCII
        // text or treating a comma inside a quoted value as a directive boundary.
        let mut quoted = false;
        let mut escaped = false;
        value
            .as_bytes()
            .split(|&byte| {
                if escaped {
                    escaped = false;
                } else if quoted && byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = !quoted;
                } else if !quoted && byte == b',' {
                    return true;
                }
                false
            })
            .any(|part| {
                // Qualified private/no-cache directives still apply. Values
                // (including quoted field-name lists) are not directive names.
                let mut name = part.split(|&byte| byte == b'=').next().unwrap_or_default();
                while matches!(name.first(), Some(b' ' | b'\t')) {
                    name = &name[1..];
                }
                while matches!(name.last(), Some(b' ' | b'\t')) {
                    name = &name[..name.len() - 1];
                }
                name.eq_ignore_ascii_case(directive.as_bytes())
            })
    })
}

#[async_trait]
impl<S, I> Handler for Cache<S, I>
where
    S: CacheStore<Key = I::Key>,
    I: CacheIssuer,
    I::Key: Clone,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        let issuer_scoped = self.issuer.is_private_scoped();
        if (self.cache_private || self.require_private_scope)
            && !issuer_scoped
            && !self.warned_unscoped_private.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                require_private_scope = self.require_private_scope,
                "Cache::cache_private(true) or require_private_scope(true) is active with an \
                 unscoped RequestIssuer; configure RequestIssuer::with_vary_header or a custom \
                 user-scoped CacheIssuer (use Cache::new_private with a scoped issuer to enforce \
                 fail-closed private isolation)"
            );
        }
        if self.require_private_scope && !issuer_scoped {
            // Completely bypass cache lookup, singleflight miss coalescing, and storage when
            // private-scope isolation is required (`Cache::new_private` or
            // `.require_private_scope(true)`) without a user-scoped issuer. Downgrading to a
            // public lookup would still allow anonymous requests to read entries previously
            // saved in a shared store by a legacy `.cache_private(true)` configuration (even
            // when those responses omitted `Set-Cookie` and `Cache-Control: private`) and
            // would risk sharing responses derived from custom auth headers across users.
            ctrl.call_next(req, depot, res).await;
            return;
        }
        let effective_cache_private = self.cache_private;

        if self.skipper.skipped(req, depot)
            || response_has_prepopulated_state(res)
            || request_disallows_reuse(req)
            // Range is not part of the default key, and hits do not apply ranges.
            || req.headers().contains_key(RANGE)
            // Hits and coalesced followers skip the origin handler. Let it
            // evaluate preconditions instead of reusing an unconditional response.
            || [IF_MATCH, IF_UNMODIFIED_SINCE, IF_NONE_MATCH, IF_MODIFIED_SINCE, IF_RANGE]
                .iter()
                .any(|header| req.headers().contains_key(header))
            || (!effective_cache_private && request_has_private_cache_headers(req))
        {
            ctrl.call_next(req, depot, res).await;
            return;
        }
        let Some(key) = self.issuer.issue(req, depot).await else {
            // No cache key means "do not cache this request"; still run the rest
            // of the chain so the handler executes instead of returning an empty
            // response.
            ctrl.call_next(req, depot, res).await;
            return;
        };
        loop {
            if let Some(cache) = self.store.load_entry(&key).await.filter(|entry| {
                entry.is_replayable(
                    res.headers(),
                    effective_cache_private,
                    self.require_private_scope,
                )
            }) {
                respond_from_cache(res, cache);
                ctrl.skip_rest();
                return;
            }
            let guard = match self.in_flight.enter(key.clone()) {
                FlightPermit::Leader(guard) => Some(guard),
                FlightPermit::Follower(flight) => {
                    // Re-enter singleflight on cancellation or upstream 5xx so
                    // waiting followers elect at most one replacement leader
                    // instead of stampeding a failing origin simultaneously.
                    // Non-error uncacheable responses (such as streaming, Vary,
                    // or no-store) fall through without serializing subsequent calls.
                    if matches!(
                        flight.wait().await,
                        FlightOutcome::Cancelled | FlightOutcome::ServerError
                    ) {
                        continue;
                    }
                    if let Some(cache) = flight.entry().filter(|entry| {
                        entry.is_replayable(
                            res.headers(),
                            effective_cache_private,
                            self.require_private_scope,
                        )
                    }) {
                        respond_from_cache(res, cache);
                        ctrl.skip_rest();
                        return;
                    }
                    None
                }
                FlightPermit::Bypass => None,
            };
            let (outcome, cached_data) = call_next_and_cache(
                &self.store,
                key,
                CacheAdmissionPolicy {
                    cache_private: effective_cache_private,
                    require_private_scope: self.require_private_scope,
                    max_body_bytes: self.max_body_bytes,
                },
                req,
                depot,
                res,
                ctrl,
            )
            .await;
            if let Some(guard) = guard {
                guard.finish(outcome, cached_data);
            }
            return;
        }
    }
}

fn respond_from_cache(res: &mut Response, cache: CachedEntry) {
    let CachedEntry {
        status,
        headers,
        body,
        ..
    } = cache;
    if let Some(status) = status {
        res.status_code(status);
    }
    // The outer context has already matched. Replace each changed name with
    // its complete final sequence so appended values appear exactly once.
    let res_headers = res.headers_mut();
    for name in headers.keys() {
        res_headers.remove(name);
        // Re-insert every cached value, keeping multi-valued headers such as
        // `Set-Cookie` intact.
        for value in headers.get_all(name) {
            res_headers.append(name.clone(), value.clone());
        }
    }
    *res.body_mut() = body.into();
}

#[cfg(test)]
mod tests {
    use std::borrow::Borrow;
    use std::collections::{HashMap, VecDeque};
    use std::convert::Infallible;
    use std::hash::Hash;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bytes::Bytes;
    #[cfg(feature = "moka-store")]
    use jiff::Timestamp;
    use salvo_core::http::HeaderMap;
    use salvo_core::http::cookie::Cookie;
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};
    use tokio::sync::{Barrier, Notify};

    use super::*;

    #[cfg(feature = "moka-store")]
    #[handler]
    async fn cached() -> String {
        format!("Hello World, my birth time is {}", Timestamp::now())
    }

    #[cfg(feature = "moka-store")]
    #[derive(Debug)]
    struct SlowCached {
        calls: Arc<AtomicUsize>,
    }

    #[cfg(feature = "moka-store")]
    #[async_trait]
    impl Handler for SlowCached {
        async fn handle(
            &self,
            _req: &mut Request,
            _depot: &mut Depot,
            res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            res.render(format!("backend call {call}"));
        }
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test]
    async fn test_cache() {
        let cache = Cache::new(
            MokaStore::builder()
                .time_to_live(std::time::Duration::from_secs(5))
                .build(),
            RequestIssuer::default(),
        );
        let router = Router::new().hoop(cache).goal(cached);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let content0 = res.take_string().await.unwrap();

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let content1 = res.take_string().await.unwrap();
        assert_eq!(content0, content1);

        tokio::time::sleep(tokio::time::Duration::from_secs(6)).await;
        let mut res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        let content2 = res.take_string().await.unwrap();

        assert_ne!(content0, content2);
    }

    #[cfg(feature = "moka-store")]
    #[handler]
    async fn server_error(res: &mut Response) {
        res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
        res.render(format!("error at {}", Timestamp::now()));
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test]
    async fn test_cache_skips_non_success_status() {
        let cache = Cache::new(
            MokaStore::builder()
                .time_to_live(std::time::Duration::from_secs(5))
                .build(),
            RequestIssuer::default(),
        );
        let router = Router::new().hoop(cache).goal(server_error);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5802")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::INTERNAL_SERVER_ERROR);
        let content0 = res.take_string().await.unwrap();

        // A non-success response must not be cached, so the backend runs again
        // and produces a fresh (different) body.
        let mut res = TestClient::get("http://127.0.0.1:5802")
            .send(&service)
            .await;
        let content1 = res.take_string().await.unwrap();
        assert_ne!(content0, content1);
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test]
    async fn test_cache_issuer_none_runs_handler() {
        let cache = Cache::new(
            MokaStore::builder()
                .time_to_live(std::time::Duration::from_secs(5))
                .build(),
            // Issuer that never produces a key: requests must still be handled.
            |_req: &mut Request, _depot: &Depot| Option::<String>::None,
        );
        let router = Router::new().hoop(cache).goal(cached);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5803")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let body = res.take_string().await.unwrap();
        assert!(body.contains("Hello World"));
    }

    #[test]
    fn test_cached_response_skips_empty_unmatched_404() {
        // No status code + empty body is sent as `404 NOT_FOUND`
        // (see `Response::into_hyper`), so its effective status is non-success
        // and it must not be cached.
        let res = Response::new();
        assert!(res.status_code.is_none() && res.body.is_none());
        assert!(cached_response(&res, HeaderMap::new(), false).is_none());
    }

    #[test]
    fn test_cached_response_caches_default_success() {
        // No status code but a body present is sent as `200 OK`, so it is cached.
        let mut res = Response::new();
        res.render("ok");
        assert!(res.status_code.is_none());
        assert!(cached_response(&res, HeaderMap::new(), false).is_some());
    }

    // Tests for RequestIssuer
    #[test]
    fn test_request_issuer_new() {
        let issuer = RequestIssuer::new();
        assert!(issuer.use_scheme);
        assert!(issuer.use_authority);
        assert!(issuer.use_path);
        assert!(issuer.use_query);
        assert!(issuer.use_method);
    }

    #[test]
    fn test_request_issuer_default() {
        let issuer = RequestIssuer::default();
        assert!(issuer.use_scheme);
        assert!(issuer.use_authority);
        assert!(issuer.use_path);
        assert!(issuer.use_query);
        assert!(issuer.use_method);
    }

    #[test]
    fn test_request_issuer_use_scheme() {
        let issuer = RequestIssuer::new().use_scheme(false);
        assert!(!issuer.use_scheme);
        assert!(issuer.use_authority);
    }

    #[test]
    fn test_request_issuer_use_authority() {
        let issuer = RequestIssuer::new().use_authority(false);
        assert!(issuer.use_scheme);
        assert!(!issuer.use_authority);
    }

    #[test]
    fn test_request_issuer_use_path() {
        let issuer = RequestIssuer::new().use_path(false);
        assert!(!issuer.use_path);
    }

    #[test]
    fn test_request_issuer_use_query() {
        let issuer = RequestIssuer::new().use_query(false);
        assert!(!issuer.use_query);
    }

    #[test]
    fn test_request_issuer_use_method() {
        let issuer = RequestIssuer::new().use_method(false);
        assert!(!issuer.use_method);
    }

    #[test]
    fn test_request_issuer_chain() {
        let issuer = RequestIssuer::new()
            .use_scheme(false)
            .use_authority(false)
            .use_path(true)
            .use_query(false)
            .use_method(true);
        assert!(!issuer.use_scheme);
        assert!(!issuer.use_authority);
        assert!(issuer.use_path);
        assert!(!issuer.use_query);
        assert!(issuer.use_method);
    }

    #[test]
    fn test_request_issuer_debug() {
        let issuer = RequestIssuer::new();
        let debug_str = format!("{issuer:?}");
        assert!(debug_str.contains("RequestIssuer"));
        assert!(debug_str.contains("use_scheme"));
    }

    #[test]
    fn test_request_issuer_clone() {
        let issuer = RequestIssuer::new().use_scheme(false);
        let cloned = issuer.clone();
        assert_eq!(issuer.use_scheme, cloned.use_scheme);
        assert_eq!(issuer.use_authority, cloned.use_authority);
    }

    // Tests for CachedBody
    #[test]
    fn test_cached_body_none() {
        let body = CachedBody::None;
        assert_eq!(body, CachedBody::None);
    }

    #[test]
    fn test_cached_body_once() {
        let bytes = Bytes::from("test data");
        let body = CachedBody::Once(bytes.clone());
        assert_eq!(body, CachedBody::Once(bytes));
    }

    #[test]
    fn test_cached_body_chunks() {
        let mut chunks = VecDeque::new();
        chunks.push_back(Bytes::from("chunk1"));
        chunks.push_back(Bytes::from("chunk2"));
        let body = CachedBody::Chunks(chunks.clone());
        assert_eq!(body, CachedBody::Chunks(chunks));
    }

    #[test]
    fn test_cached_body_try_from_res_body_none() {
        let res_body = ResBody::None;
        let result: Result<CachedBody, _> = (&res_body).try_into();
        assert_eq!(result.unwrap(), CachedBody::None);
    }

    #[test]
    fn test_cached_body_try_from_res_body_once() {
        let bytes = Bytes::from("test");
        let res_body = ResBody::Once(bytes.clone());
        let result: Result<CachedBody, _> = (&res_body).try_into();
        assert_eq!(result.unwrap(), CachedBody::Once(bytes));
    }

    #[test]
    fn test_cached_body_try_from_res_body_chunks() {
        let mut chunks = VecDeque::new();
        chunks.push_back(Bytes::from("chunk1"));
        chunks.push_back(Bytes::from("chunk2"));
        let res_body = ResBody::Chunks(chunks.clone());
        let result: Result<CachedBody, _> = (&res_body).try_into();
        assert_eq!(
            result.unwrap(),
            CachedBody::Once(Bytes::from_static(b"chunk1chunk2"))
        );
    }

    #[test]
    fn test_cached_body_into_res_body_none() {
        let cb = CachedBody::None;
        let res_body: ResBody = cb.into();
        assert!(matches!(res_body, ResBody::None));
    }

    #[test]
    fn test_cached_body_into_res_body_once() {
        let bytes = Bytes::from("test");
        let cb = CachedBody::Once(bytes.clone());
        let res_body: ResBody = cb.into();
        assert!(matches!(res_body, ResBody::Once(b) if b == bytes));
    }

    #[test]
    fn test_cached_body_into_res_body_chunks() {
        let mut chunks = VecDeque::new();
        chunks.push_back(Bytes::from("chunk1"));
        let cb = CachedBody::Chunks(chunks);
        let res_body: ResBody = cb.into();
        assert!(matches!(res_body, ResBody::Chunks(_)));
    }

    #[test]
    fn test_cached_body_debug() {
        let body = CachedBody::None;
        let debug_str = format!("{body:?}");
        assert!(debug_str.contains("None"));

        let body = CachedBody::Once(Bytes::from("test"));
        let debug_str = format!("{body:?}");
        assert!(debug_str.contains("Once"));
    }

    #[test]
    fn test_cached_body_clone() {
        let body = CachedBody::Once(Bytes::from("test"));
        let cloned = body.clone();
        assert_eq!(body, cloned);
    }

    // Tests for CachedEntry
    #[test]
    fn test_cached_entry_new() {
        let entry = CachedEntry::new(Some(StatusCode::OK), HeaderMap::new(), CachedBody::None);
        assert_eq!(entry.status, Some(StatusCode::OK));
        assert!(entry.headers.is_empty());
        assert_eq!(entry.body, CachedBody::None);
    }

    #[test]
    fn test_cached_entry_status() {
        let entry = CachedEntry::new(
            Some(StatusCode::NOT_FOUND),
            HeaderMap::new(),
            CachedBody::None,
        );
        assert_eq!(entry.status(), Some(StatusCode::NOT_FOUND));
    }

    #[test]
    fn test_cached_entry_status_none() {
        let entry = CachedEntry::new(None, HeaderMap::new(), CachedBody::None);
        assert_eq!(entry.status(), None);
    }

    #[test]
    fn test_cached_entry_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", "application/json".parse().unwrap());
        let entry = CachedEntry::new(Some(StatusCode::OK), headers.clone(), CachedBody::None);
        assert_eq!(entry.headers().len(), 1);
        assert!(entry.headers().contains_key("Content-Type"));
    }

    #[test]
    fn test_cached_entry_body() {
        let body = CachedBody::Once(Bytes::from("test body"));
        let entry = CachedEntry::new(Some(StatusCode::OK), HeaderMap::new(), body.clone());
        assert_eq!(entry.body(), &body);
    }

    #[test]
    fn test_cached_entry_debug() {
        let entry = CachedEntry::new(Some(StatusCode::OK), HeaderMap::new(), CachedBody::None);
        let debug_str = format!("{entry:?}");
        assert!(debug_str.contains("CachedEntry"));
        assert!(debug_str.contains("status"));
    }

    #[test]
    fn reconstructed_entries_need_their_saved_outer_header_context() {
        let mut before = HeaderMap::new();
        before.insert("x-default", "from-outer".parse().unwrap());
        let unknown = CachedEntry::new(Some(StatusCode::OK), HeaderMap::new(), CachedBody::None);
        assert!(!unknown.matches_outer_headers(&before));
        assert!(!unknown.matches_outer_headers(&HeaderMap::new()));

        let restored = unknown.with_outer_header_context(before.clone());
        assert_eq!(restored.outer_header_context(), Some(&before));
        assert!(restored.matches_outer_headers(&before));
        assert!(!restored.matches_outer_headers(&HeaderMap::new()));
    }

    #[test]
    fn handler_response_headers_excludes_untouched_outer_headers() {
        // An outer middleware set `x-request-id` before the handler ran; the
        // handler only added `content-type`. The per-request `x-request-id` must
        // be left out of the entry so later hits keep their own fresh value.
        let mut before = HeaderMap::new();
        before.insert("x-request-id", "req-1".parse().unwrap());
        let mut after = before.clone();
        after.insert("content-type", "text/plain".parse().unwrap());

        let stored = handler_response_headers(&before, &after);
        assert!(!stored.contains_key("x-request-id"));
        assert_eq!(stored.get("content-type").unwrap(), "text/plain");
    }

    #[test]
    fn cached_response_skips_when_handler_removes_outer_header() {
        // An outer middleware set `x-default` before the cache; the handler
        // removed it. The entry cannot represent that deletion, so the response
        // must not be cached (otherwise hits would keep the stale `x-default`).
        let mut before = HeaderMap::new();
        before.insert("x-default", "from-outer".parse().unwrap());

        let mut res = Response::new();
        res.body(ResBody::Once(Bytes::from_static(b"cached")));
        // `res` does not carry `x-default`, i.e. the handler dropped it.
        assert!(cached_response(&res, before.clone(), false).is_none());
        assert!(cached_response(&res, before, true).is_none());

        // Sanity: with no pre-cache header to drop, the same response caches.
        assert!(cached_response(&res, HeaderMap::new(), false).is_some());
    }

    #[test]
    fn handler_response_headers_includes_handler_overrides() {
        // CORS `CallNext::After` writes a default before the handler runs; the
        // handler overwrites it. The overridden value must be cached so hits
        // reproduce it instead of the pre-cache default.
        let mut before = HeaderMap::new();
        before.insert(
            "access-control-allow-origin",
            "https://default.example".parse().unwrap(),
        );
        let mut after = HeaderMap::new();
        after.insert(
            "access-control-allow-origin",
            "https://handler.example".parse().unwrap(),
        );

        let stored = handler_response_headers(&before, &after);
        assert_eq!(
            stored.get("access-control-allow-origin").unwrap(),
            "https://handler.example"
        );
    }

    #[test]
    fn respond_from_cache_overrides_handler_headers_but_keeps_outer() {
        // The entry only carries handler-produced headers. On a hit they must
        // override same-named pre-cache defaults, while outer headers absent
        // from the entry (a fresh per-request `x-request-id`) are preserved.
        let mut entry_headers = HeaderMap::new();
        entry_headers.insert(
            "access-control-allow-origin",
            "https://handler.example".parse().unwrap(),
        );
        entry_headers.insert("content-type", "text/plain".parse().unwrap());
        let entry = CachedEntry::new(
            Some(StatusCode::OK),
            entry_headers,
            CachedBody::Once(Bytes::from_static(b"cached")),
        );

        let mut res = Response::new();
        res.headers_mut()
            .insert("x-request-id", "fresh-for-this-request".parse().unwrap());
        res.headers_mut().insert(
            "access-control-allow-origin",
            "https://default.example".parse().unwrap(),
        );

        respond_from_cache(&mut res, entry);

        assert_eq!(
            res.headers().get("x-request-id").unwrap(),
            "fresh-for-this-request"
        );
        assert_eq!(
            res.headers().get("access-control-allow-origin").unwrap(),
            "https://handler.example"
        );
        assert_eq!(res.headers().get("content-type").unwrap(), "text/plain");
    }

    #[test]
    fn respond_from_cache_restores_multi_valued_headers() {
        let mut cached_headers = HeaderMap::new();
        cached_headers.append(SET_COOKIE, "a=1".parse().unwrap());
        cached_headers.append(SET_COOKIE, "b=2".parse().unwrap());
        let entry = CachedEntry::new(Some(StatusCode::OK), cached_headers, CachedBody::None);

        let mut res = Response::new();
        respond_from_cache(&mut res, entry);

        let cookies: Vec<_> = res
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(cookies, vec!["a=1", "b=2"]);
    }

    #[test]
    fn test_cached_entry_clone() {
        let entry = CachedEntry::new(
            Some(StatusCode::OK),
            HeaderMap::new(),
            CachedBody::Once(Bytes::from("test")),
        );
        let cloned = entry.clone();
        assert_eq!(entry.status, cloned.status);
        assert_eq!(entry.body, cloned.body);
    }

    // Tests for Cache
    #[cfg(feature = "moka-store")]
    #[test]
    fn test_cache_new() {
        let cache = Cache::new(MokaStore::<String>::new(100), RequestIssuer::default());
        assert!(format!("{cache:?}").contains("Cache"));
    }

    #[test]
    fn in_flight_limit_bypasses_new_keys_when_full() {
        let in_flight = Arc::new(InFlight::new(1));
        let FlightPermit::Leader(first) = in_flight.enter("a") else {
            panic!("first key should lead an in-flight request");
        };

        assert!(matches!(in_flight.enter("a"), FlightPermit::Follower(_)));
        assert!(matches!(in_flight.enter("b"), FlightPermit::Bypass));

        drop(first);
        assert!(matches!(in_flight.enter("b"), FlightPermit::Leader(_)));
    }

    #[test]
    fn completed_misses_behind_a_live_leader_remain_bounded() {
        let flights = Arc::new(InFlight::new(2 * MAX_IN_FLIGHT_SHARDS));
        let first = 0_u64;
        let shard = flights.shard_for(&first);
        let FlightPermit::Leader(_held) = flights.enter(first) else {
            panic!("expected a leader");
        };
        let next = (1..)
            .find(|k| std::ptr::eq(shard, flights.shard_for(k)))
            .unwrap();
        for _ in 0..1000 {
            let FlightPermit::Leader(_short) = flights.enter(next) else {
                panic!("expected an independent leader");
            };
        }
        let shard = mutex_lock(shard);
        assert_eq!(shard.entries.len(), 1);
        assert_eq!(shard.uncoalesced.front().map(|(key, _)| *key), Some(first));
        assert!(
            shard.uncoalesced.len() <= 2 * shard.capacity,
            "capacity={}, queued={}",
            shard.capacity,
            shard.uncoalesced.len()
        );
    }

    #[test]
    fn random_unfollowed_misses_do_not_disable_hot_key_coalescing() {
        let in_flight = Arc::new(InFlight::new(64));
        // Hold 128 unique random unfollowed flights open (exceeding max_entries = 64).
        let mut singleton_guards = Vec::with_capacity(128);
        for idx in 0..128 {
            let FlightPermit::Leader(guard) = in_flight.enter(format!("random-{idx}")) else {
                panic!("unfollowed singleton entries should evict oldest uncoalesced entry");
            };
            singleton_guards.push(guard);
        }

        // A hot key arriving under random-miss pressure still leads and coalesces followers,
        // and once coalesced it is protected from eviction by subsequent random probes.
        let FlightPermit::Leader(hot_leader) = in_flight.enter("hot-key".to_owned()) else {
            panic!("hot key must still acquire leader permit");
        };
        assert!(matches!(
            in_flight.enter("hot-key".to_owned()),
            FlightPermit::Follower(_)
        ));
        for idx in 128..256 {
            let _ = in_flight.enter(format!("random-{idx}"));
        }
        assert!(
            matches!(
                in_flight.enter("hot-key".to_owned()),
                FlightPermit::Follower(_)
            ),
            "coalesced hot key must not be evicted by unfollowed random probes"
        );
        drop(hot_leader);
        drop(singleton_guards);
    }

    #[cfg(feature = "moka-store")]
    #[test]
    fn cache_max_in_flight_can_disable_coalescing() {
        let cache =
            Cache::new(MokaStore::<String>::new(100), RequestIssuer::default()).max_in_flight(0);

        assert!(matches!(
            cache.in_flight.enter("uncached".to_owned()),
            FlightPermit::Bypass
        ));
    }

    #[test]
    fn cached_response_skips_private_cache_headers_by_default() {
        // Privacy heuristics only restrict a *shared* cache; a private cache
        // (`cache_private(true)`) may still store these.
        for (name, value) in [(SET_COOKIE, "sid=abc"), (CACHE_CONTROL, "private")] {
            let mut res = Response::new();
            res.body(ResBody::Once(Bytes::from_static(b"cached")));
            res.headers_mut().insert(name, value.parse().unwrap());
            assert!(cached_response(&res, HeaderMap::new(), false).is_none());
            assert!(cached_response(&res, HeaderMap::new(), true).is_some());
        }
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test]
    async fn cookie_jar_changes_are_not_cached() {
        #[derive(Debug)]
        struct CookiePage {
            calls: Arc<AtomicUsize>,
            remove: bool,
        }
        #[async_trait]
        impl Handler for CookiePage {
            async fn handle(
                &self,
                _req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if self.remove {
                    res.remove_cookie("session");
                } else {
                    res.add_cookie(salvo_core::http::cookie::Cookie::new(
                        "session",
                        format!("session-{call}"),
                    ));
                }
                res.render(format!("session-specific body {call}"));
            }
        }

        for cache_private in [false, true] {
            for remove in [false, true] {
                let calls = Arc::new(AtomicUsize::new(0));
                let cache = Cache::new(MokaStore::new(100), RequestIssuer::default())
                    .cache_private(cache_private);
                let service = Service::new(Router::new().hoop(cache).goal(CookiePage {
                    calls: calls.clone(),
                    remove,
                }));
                for call in 1..=2 {
                    let mut res = TestClient::get("http://example.test/").send(&service).await;
                    assert!(res.headers().contains_key(SET_COOKIE));
                    assert_eq!(
                        res.take_string().await.unwrap(),
                        format!("session-specific body {call}")
                    );
                }
                assert_eq!(calls.load(Ordering::SeqCst), 2);
            }
        }
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test]
    async fn range_requests_bypass_cached_full_responses() {
        #[handler]
        async fn range_page(req: &mut Request, res: &mut Response) {
            if req.headers().contains_key(salvo_core::http::header::RANGE) {
                res.status_code(StatusCode::PARTIAL_CONTENT);
                res.add_header("content-range", "bytes 0-1/4", true)
                    .unwrap();
                res.render("ab");
            } else {
                res.render("abcd");
            }
        }

        // Exercise both request orders: a range must neither poison the full entry
        // nor receive an already cached full representation.
        for range_first in [false, true] {
            let cache = Cache::new(MokaStore::new(100), RequestIssuer::default());
            let service = Service::new(Router::new().hoop(cache).get(range_page));
            for range in [range_first, !range_first, range_first] {
                let request = TestClient::get("http://example.test/");
                let request = if range {
                    request.add_header("range", "bytes=0-1", true)
                } else {
                    request
                };
                let mut res = request.send(&service).await;
                assert_eq!(
                    res.status_code,
                    Some(if range {
                        StatusCode::PARTIAL_CONTENT
                    } else {
                        StatusCode::OK
                    })
                );
                assert_eq!(
                    res.take_string().await.unwrap(),
                    if range { "ab" } else { "abcd" }
                );
            }
        }
    }

    #[test]
    fn cached_response_rejects_partial_representations() {
        for cache_private in [false, true] {
            let mut res = Response::new();
            res.render("ab");
            res.status_code(StatusCode::PARTIAL_CONTENT);
            assert!(cached_response(&res, HeaderMap::new(), cache_private).is_none());

            // Also reject an incomplete representation with an incorrect 200 status.
            res.status_code(StatusCode::OK);
            res.add_header("content-range", "bytes 0-1/4", true)
                .unwrap();
            assert!(cached_response(&res, HeaderMap::new(), cache_private).is_none());
        }
    }

    #[test]
    fn cached_response_never_stores_vary() {
        // The store never folds the varied request headers into the key, so a
        // `Vary` response cannot be told apart from another representation and is
        // not cached in either mode (otherwise one client's representation would be
        // replayed to clients that negotiated differently).
        let mut res = Response::new();
        res.body(ResBody::Once(Bytes::from_static(b"cached")));
        res.headers_mut()
            .insert(VARY, "accept-language".parse().unwrap());
        assert!(cached_response(&res, HeaderMap::new(), false).is_none());
        assert!(cached_response(&res, HeaderMap::new(), true).is_none());
    }

    #[test]
    fn cached_response_never_stores_no_store_or_no_cache() {
        // `no-store`/`no-cache` forbid caching in any cache, so they must be
        // honored even in private-cache mode.
        for value in ["max-age=60, no-store", "no-cache", "public, no-cache"] {
            let mut res = Response::new();
            res.body(ResBody::Once(Bytes::from_static(b"cached")));
            res.headers_mut()
                .insert(CACHE_CONTROL, value.parse().unwrap());
            assert!(cached_response(&res, HeaderMap::new(), false).is_none());
            assert!(cached_response(&res, HeaderMap::new(), true).is_none());
        }
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test]
    async fn authorization_requests_are_not_cached_by_default() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cache = Cache::new(
            MokaStore::builder()
                .time_to_live(std::time::Duration::from_secs(60))
                .build(),
            RequestIssuer::default(),
        );
        let router = Arc::new(Router::new().hoop(cache).goal(SlowCached {
            calls: calls.clone(),
        }));

        for _ in 0..2 {
            let mut res = TestClient::get("http://127.0.0.1:5801")
                .add_header(AUTHORIZATION, "Bearer token", true)
                .send(router.clone())
                .await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            let _ = res.take_string().await.unwrap();
        }

        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[cfg(feature = "moka-store")]
    #[test]
    fn test_cache_debug() {
        let cache = Cache::new(MokaStore::<String>::new(100), RequestIssuer::default());
        let debug_str = format!("{cache:?}");
        assert!(debug_str.contains("Cache"));
        assert!(debug_str.contains("store"));
        assert!(debug_str.contains("issuer"));
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test]
    async fn test_cache_same_path_same_content() {
        let cache = Cache::new(
            MokaStore::builder()
                .time_to_live(std::time::Duration::from_secs(60))
                .build(),
            RequestIssuer::default(),
        );
        let router = Router::new().hoop(cache).goal(cached);
        let service = Service::new(router);

        let mut res1 = TestClient::get("http://127.0.0.1:5801/same-path")
            .send(&service)
            .await;
        let content1 = res1.take_string().await.unwrap();

        let mut res2 = TestClient::get("http://127.0.0.1:5801/same-path")
            .send(&service)
            .await;
        let content2 = res2.take_string().await.unwrap();

        // Same path should return cached content
        assert_eq!(content1, content2);
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_cache_coalesces_concurrent_misses() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cache = Cache::new(
            MokaStore::builder()
                .time_to_live(std::time::Duration::from_secs(60))
                .build(),
            RequestIssuer::default(),
        );
        let router = Arc::new(Router::new().hoop(cache).goal(SlowCached {
            calls: calls.clone(),
        }));
        let barrier = Arc::new(tokio::sync::Barrier::new(16));

        let mut tasks = Vec::new();
        for _ in 0..16 {
            let router = router.clone();
            let barrier = barrier.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                let mut res = TestClient::get("http://127.0.0.1:5801").send(router).await;
                res.take_string().await.unwrap()
            }));
        }

        let mut bodies = Vec::new();
        for task in tasks {
            bodies.push(task.await.unwrap());
        }

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(bodies.iter().all(|body| body == &bodies[0]));
    }

    #[test]
    fn cloned_cached_entry_shares_outer_header_context_arc() {
        let mut outer = HeaderMap::new();
        outer.insert("x-outer", "policy".parse().unwrap());
        let entry = CachedEntry::new(Some(StatusCode::OK), HeaderMap::new(), CachedBody::None)
            .with_outer_header_context(outer);
        let cloned = entry.clone();
        assert!(std::ptr::eq(
            entry.outer_header_context().unwrap(),
            cloned.outer_header_context().unwrap()
        ));
    }

    #[cfg(feature = "moka-store")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_503_followers_do_not_stampede_upstream() {
        #[derive(Debug)]
        struct Failing503Handler {
            calls: Arc<AtomicUsize>,
            active: Arc<AtomicUsize>,
            max_active: Arc<AtomicUsize>,
            recover_after: Option<usize>,
        }

        #[async_trait]
        impl Handler for Failing503Handler {
            async fn handle(
                &self,
                _req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let current_active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(current_active, Ordering::SeqCst);
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);

                if self.recover_after.is_some_and(|threshold| call > threshold) {
                    res.status_code(StatusCode::OK);
                    res.render(format!("recovered-{call}"));
                } else {
                    res.status_code(StatusCode::SERVICE_UNAVAILABLE);
                    res.render("upstream overloaded");
                }
            }
        }

        // 1. Persistent 503: 16 concurrent requests must never stampede upstream in parallel.
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let cache = Cache::new(
            MokaStore::builder()
                .time_to_live(std::time::Duration::from_secs(60))
                .build(),
            RequestIssuer::default(),
        );
        let router = Arc::new(Router::with_path("overloaded").hoop(cache).goal(
            Failing503Handler {
                calls: calls.clone(),
                active: active.clone(),
                max_active: max_active.clone(),
                recover_after: None,
            },
        ));
        let barrier = Arc::new(tokio::sync::Barrier::new(16));

        let mut tasks = Vec::with_capacity(16);
        for _ in 0..16 {
            let router = router.clone();
            let barrier = barrier.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                TestClient::get("http://127.0.0.1:5801/overloaded")
                    .send(router)
                    .await
                    .status_code
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), Some(StatusCode::SERVICE_UNAVAILABLE));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 16);
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "503 singleflight followers must elect at most one replacement leader at a time"
        );

        // 2. Transient 503 followed by 200 OK: first leader fails, one elected replacement
        // leader populates the cache, and remaining 14 followers reuse the cached 200 response.
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let cache = Cache::new(
            MokaStore::builder()
                .time_to_live(std::time::Duration::from_secs(60))
                .build(),
            RequestIssuer::default(),
        );
        let router = Arc::new(
            Router::with_path("transient")
                .hoop(cache)
                .goal(Failing503Handler {
                    calls: calls.clone(),
                    active: active.clone(),
                    max_active: max_active.clone(),
                    recover_after: Some(1),
                }),
        );
        let barrier = Arc::new(tokio::sync::Barrier::new(16));

        let mut tasks = Vec::with_capacity(16);
        for _ in 0..16 {
            let router = router.clone();
            let barrier = barrier.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                TestClient::get("http://127.0.0.1:5801/transient")
                    .send(router)
                    .await
                    .status_code
            }));
        }
        let mut statuses = Vec::with_capacity(16);
        for task in tasks {
            statuses.push(task.await.unwrap().unwrap());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert_eq!(
            statuses
                .iter()
                .filter(|&&s| s == StatusCode::SERVICE_UNAVAILABLE)
                .count(),
            1
        );
        assert_eq!(
            statuses.iter().filter(|&&s| s == StatusCode::OK).count(),
            15
        );
    }

    #[derive(Debug, Default)]
    struct RecordingStoreInner {
        entries: Mutex<HashMap<String, CachedEntry>>,
        loads: AtomicUsize,
        saves: AtomicUsize,
        second_load: Notify,
    }

    #[derive(Clone, Debug, Default)]
    struct RecordingStore(Arc<RecordingStoreInner>);

    impl RecordingStore {
        fn loads(&self) -> usize {
            self.0.loads.load(Ordering::SeqCst)
        }

        fn saves(&self) -> usize {
            self.0.saves.load(Ordering::SeqCst)
        }
    }

    impl CacheStore for RecordingStore {
        type Error = Infallible;
        type Key = String;

        async fn load_entry<Q>(&self, key: &Q) -> Option<CachedEntry>
        where
            Self::Key: Borrow<Q>,
            Q: Hash + Eq + Sync,
        {
            if self.0.loads.fetch_add(1, Ordering::SeqCst) == 1 {
                self.0.second_load.notify_one();
            }
            mutex_lock(&self.0.entries).get(key).cloned()
        }

        async fn save_entry(&self, key: Self::Key, data: CachedEntry) -> Result<(), Self::Error> {
            self.0.saves.fetch_add(1, Ordering::SeqCst);
            mutex_lock(&self.0.entries).insert(key, data);
            Ok(())
        }
    }

    #[handler]
    async fn outer_prepopulate(
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        res.add_header("x-outer", "shared", true).unwrap();
        if req.headers().contains_key("x-read-cookies") {
            let _ = req.cookies();
            let _ = res.cookies();
        }
        if let Some(prefix) = req.headers().get("x-pre-body") {
            res.write_body(prefix.as_bytes().to_vec()).unwrap();
        }
        if let Some(code) = req.headers().get("x-pre-status") {
            let status = StatusCode::from_bytes(code.as_bytes()).unwrap();
            res.status_code(status);
        }
        if let Some(cookie_val) = req.headers().get("x-add-cookie") {
            res.add_cookie(Cookie::new(
                "outer_notice",
                cookie_val.to_str().unwrap().to_owned(),
            ));
        }
        if let Some(cookie_name) = req.headers().get("x-remove-cookie") {
            res.remove_cookie(cookie_name.to_str().unwrap());
        }
        ctrl.call_next(req, depot, res).await;
    }

    #[derive(Debug)]
    struct AppendOkHandler {
        calls: Arc<AtomicUsize>,
        barrier: Option<Arc<Barrier>>,
    }

    #[async_trait]
    impl Handler for AppendOkHandler {
        async fn handle(
            &self,
            _req: &mut Request,
            _depot: &mut Depot,
            res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(barrier) = &self.barrier {
                barrier.wait().await;
            }
            res.write_body("ok").unwrap();
        }
    }

    #[tokio::test]
    async fn prepopulated_body_sequential_requests_do_not_leak_or_pollute_store() {
        let store = RecordingStore::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let issuer_calls = Arc::new(AtomicUsize::new(0));
        let issuer_counter = issuer_calls.clone();
        let cache = Cache::new(store.clone(), move |req: &mut Request, _depot: &Depot| {
            issuer_counter.fetch_add(1, Ordering::SeqCst);
            Some(req.uri().path().to_owned())
        });
        let service = Service::new(
            Router::with_path("item")
                .hoop(outer_prepopulate)
                .hoop(cache)
                .get(AppendOkHandler {
                    calls: calls.clone(),
                    barrier: None,
                }),
        );

        let mut res_a = TestClient::get("http://localhost/item")
            .add_header("x-pre-body", "A/", true)
            .send(&service)
            .await;
        assert_eq!(res_a.status_code, Some(StatusCode::OK));
        assert_eq!(res_a.headers()["x-outer"], "shared");
        assert_eq!(res_a.take_string().await.unwrap(), "A/ok");

        let mut res_b = TestClient::get("http://localhost/item")
            .add_header("x-pre-body", "B/", true)
            .send(&service)
            .await;
        assert_eq!(res_b.status_code, Some(StatusCode::OK));
        assert_eq!(res_b.headers()["x-outer"], "shared");
        assert_eq!(res_b.take_string().await.unwrap(), "B/ok");

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(issuer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.loads(), 0);
        assert_eq!(store.saves(), 0);

        // A subsequent plain request sees an unpolluted cold store, receives "ok", and caches it.
        for _ in 0..2 {
            let mut plain = TestClient::get("http://localhost/item")
                .send(&service)
                .await;
            assert_eq!(plain.status_code, Some(StatusCode::OK));
            assert_eq!(plain.headers()["x-outer"], "shared");
            assert_eq!(plain.take_string().await.unwrap(), "ok");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(store.saves(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn prepopulated_body_concurrent_requests_do_not_coalesce() {
        // 1. Two concurrent pre-written requests ("A/" and "B/") must overlap inside the
        // downstream handler without coalescing and each preserve its own body prefix.
        let store = RecordingStore::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let router = Arc::new(
            Router::with_path("item")
                .hoop(outer_prepopulate)
                .hoop(Cache::new(store.clone(), RequestIssuer::default()))
                .get(AppendOkHandler {
                    calls: calls.clone(),
                    barrier: Some(barrier),
                }),
        );

        let router_a = router.clone();
        let task_a = tokio::spawn(async move {
            let mut res = TestClient::get("http://localhost/item")
                .add_header("x-pre-body", "A/", true)
                .send(router_a)
                .await;
            (res.status_code, res.take_string().await.unwrap())
        });
        let router_b = router.clone();
        let task_b = tokio::spawn(async move {
            let mut res = TestClient::get("http://localhost/item")
                .add_header("x-pre-body", "B/", true)
                .send(router_b)
                .await;
            (res.status_code, res.take_string().await.unwrap())
        });

        let ((status_a, body_a), (status_b, body_b)) =
            tokio::time::timeout(Duration::from_secs(3), async {
                (task_a.await.unwrap(), task_b.await.unwrap())
            })
            .await
            .expect("concurrent pre-populated requests must not deadlock in singleflight");
        assert_eq!(status_a, Some(StatusCode::OK));
        assert_eq!(body_a, "A/ok");
        assert_eq!(status_b, Some(StatusCode::OK));
        assert_eq!(body_b, "B/ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(store.loads(), 0);
        assert_eq!(store.saves(), 0);

        // 2. Plain leader in-flight + concurrent plain follower + concurrent pre-written "B/":
        // "B/" bypasses the active flight immediately and gets "B/ok", while the plain follower
        // still coalesces behind the plain leader and gets "ok".
        #[derive(Debug)]
        struct GatedAppendOk {
            calls: Arc<AtomicUsize>,
            hold_tag: &'static str,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait]
        impl Handler for GatedAppendOk {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if req
                    .headers()
                    .get("x-hold")
                    .is_some_and(|v| v.as_bytes() == self.hold_tag.as_bytes())
                {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                res.write_body("ok").unwrap();
            }
        }

        let store = RecordingStore::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let router = Arc::new(
            Router::with_path("item")
                .hoop(outer_prepopulate)
                .hoop(Cache::new(store.clone(), RequestIssuer::default()))
                .get(GatedAppendOk {
                    calls: calls.clone(),
                    hold_tag: "plain-leader",
                    entered: entered.clone(),
                    release: release.clone(),
                }),
        );

        let leader_router = router.clone();
        let plain_leader = tokio::spawn(async move {
            let mut res = TestClient::get("http://localhost/item")
                .add_header("x-hold", "plain-leader", true)
                .send(leader_router)
                .await;
            res.take_string().await.unwrap()
        });
        tokio::time::timeout(Duration::from_secs(3), entered.notified())
            .await
            .unwrap();

        let follower_router = router.clone();
        let plain_follower = tokio::spawn(async move {
            let mut res = TestClient::get("http://localhost/item")
                .send(follower_router)
                .await;
            res.take_string().await.unwrap()
        });
        tokio::time::timeout(Duration::from_secs(3), store.0.second_load.notified())
            .await
            .unwrap();

        let mut prewritten_b = tokio::time::timeout(
            Duration::from_secs(3),
            TestClient::get("http://localhost/item")
                .add_header("x-pre-body", "B/", true)
                .send(router.clone()),
        )
        .await
        .expect("pre-written request must bypass in-flight leader without waiting");
        assert_eq!(prewritten_b.take_string().await.unwrap(), "B/ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        release.notify_one();
        assert_eq!(plain_leader.await.unwrap(), "ok");
        assert_eq!(plain_follower.await.unwrap(), "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(store.saves(), 1);

        // 3. Reverse arrival order: pre-written "A/" is held inside the downstream handler first;
        // a concurrent plain request must not coalesce behind "A/" and must cache "ok" cleanly.
        let store = RecordingStore::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let router = Arc::new(
            Router::with_path("item")
                .hoop(outer_prepopulate)
                .hoop(Cache::new(store.clone(), RequestIssuer::default()))
                .get(GatedAppendOk {
                    calls: calls.clone(),
                    hold_tag: "prewritten-a",
                    entered: entered.clone(),
                    release: release.clone(),
                }),
        );

        let a_router = router.clone();
        let held_a = tokio::spawn(async move {
            let mut res = TestClient::get("http://localhost/item")
                .add_header("x-pre-body", "A/", true)
                .add_header("x-hold", "prewritten-a", true)
                .send(a_router)
                .await;
            res.take_string().await.unwrap()
        });
        tokio::time::timeout(Duration::from_secs(3), entered.notified())
            .await
            .unwrap();

        let mut concurrent_plain = tokio::time::timeout(
            Duration::from_secs(3),
            TestClient::get("http://localhost/item").send(router.clone()),
        )
        .await
        .expect("plain request must not wait on bypassed pre-written request");
        assert_eq!(concurrent_plain.take_string().await.unwrap(), "ok");
        assert_eq!(store.saves(), 1);

        release.notify_one();
        assert_eq!(held_a.await.unwrap(), "A/ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let mut hit = TestClient::get("http://localhost/item").send(router).await;
        assert_eq!(hit.take_string().await.unwrap(), "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn prewarmed_cache_bypasses_prepopulated_body_and_preserves_entry() {
        let store = RecordingStore::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let service = Service::new(
            Router::with_path("item")
                .hoop(outer_prepopulate)
                .hoop(Cache::new(store.clone(), RequestIssuer::default()))
                .get(AppendOkHandler {
                    calls: calls.clone(),
                    barrier: None,
                }),
        );

        // Warm the cache with a normal request ("ok", 200 OK).
        for _ in 0..2 {
            let mut warm = TestClient::get("http://localhost/item")
                .send(&service)
                .await;
            assert_eq!(warm.status_code, Some(StatusCode::OK));
            assert_eq!(warm.take_string().await.unwrap(), "ok");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.saves(), 1);
        let loads_after_warm = store.loads();

        // Pre-written body "A/" bypasses the pre-warmed cache and executes downstream.
        let mut res_a = TestClient::get("http://localhost/item")
            .add_header("x-pre-body", "A/", true)
            .send(&service)
            .await;
        assert_eq!(res_a.status_code, Some(StatusCode::OK));
        assert_eq!(res_a.take_string().await.unwrap(), "A/ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(store.loads(), loads_after_warm);
        assert_eq!(store.saves(), 1);

        // Even an empty pre-allocated buffer (`ResBody::Once(Bytes::new())`) bypasses cleanly.
        let mut res_empty_prefix = TestClient::get("http://localhost/item")
            .add_header("x-pre-body", "", true)
            .send(&service)
            .await;
        assert_eq!(res_empty_prefix.status_code, Some(StatusCode::OK));
        assert_eq!(res_empty_prefix.take_string().await.unwrap(), "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(store.loads(), loads_after_warm);
        assert_eq!(store.saves(), 1);

        // Normal requests still hit the intact pre-warmed "ok" entry.
        let mut hit = TestClient::get("http://localhost/item")
            .send(&service)
            .await;
        assert_eq!(hit.status_code, Some(StatusCode::OK));
        assert_eq!(hit.take_string().await.unwrap(), "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn prepopulated_status_codes_bypass_cold_coalescing_and_prewarmed_cache() {
        #[derive(Debug)]
        struct NumberedStatusAwareHandler {
            calls: Arc<AtomicUsize>,
            set_default_ok: bool,
            barrier: Option<Arc<Barrier>>,
        }

        #[async_trait]
        impl Handler for NumberedStatusAwareHandler {
            async fn handle(
                &self,
                _req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some(barrier) = &self.barrier {
                    barrier.wait().await;
                }
                if self.set_default_ok && res.status_code.is_none() {
                    res.status_code(StatusCode::OK);
                }
                res.write_body(format!("call-{call}")).unwrap();
            }
        }

        // 1. Cold sequential 201 Created vs 202 Accepted: neither stores nor leaks status.
        let store = RecordingStore::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let service = Service::new(
            Router::with_path("status")
                .hoop(outer_prepopulate)
                .hoop(Cache::new(store.clone(), RequestIssuer::default()))
                .get(NumberedStatusAwareHandler {
                    calls: calls.clone(),
                    set_default_ok: false,
                    barrier: None,
                }),
        );

        let mut created = TestClient::get("http://localhost/status")
            .add_header("x-pre-status", "201", true)
            .send(&service)
            .await;
        assert_eq!(created.status_code, Some(StatusCode::CREATED));
        assert_eq!(created.take_string().await.unwrap(), "call-1");

        let mut accepted = TestClient::get("http://localhost/status")
            .add_header("x-pre-status", "202", true)
            .send(&service)
            .await;
        assert_eq!(accepted.status_code, Some(StatusCode::ACCEPTED));
        assert_eq!(accepted.take_string().await.unwrap(), "call-2");
        assert_eq!(store.loads(), 0);
        assert_eq!(store.saves(), 0);

        // 2. Cold concurrent 201 Created vs 202 Accepted overlapping at a barrier.
        let concurrent_store = RecordingStore::default();
        let concurrent_calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let router = Arc::new(
            Router::with_path("status")
                .hoop(outer_prepopulate)
                .hoop(Cache::new(
                    concurrent_store.clone(),
                    RequestIssuer::default(),
                ))
                .get(NumberedStatusAwareHandler {
                    calls: concurrent_calls.clone(),
                    set_default_ok: true,
                    barrier: Some(barrier),
                }),
        );

        let r1 = router.clone();
        let t201 = tokio::spawn(async move {
            TestClient::get("http://localhost/status")
                .add_header("x-pre-status", "201", true)
                .send(r1)
                .await
                .status_code
        });
        let r2 = router.clone();
        let t202 = tokio::spawn(async move {
            TestClient::get("http://localhost/status")
                .add_header("x-pre-status", "202", true)
                .send(r2)
                .await
                .status_code
        });
        let (s201, s202) = tokio::time::timeout(Duration::from_secs(3), async {
            (t201.await.unwrap(), t202.await.unwrap())
        })
        .await
        .expect("concurrent preset-status requests must not coalesce");
        assert_eq!(s201, Some(StatusCode::CREATED));
        assert_eq!(s202, Some(StatusCode::ACCEPTED));
        assert_eq!(concurrent_calls.load(Ordering::SeqCst), 2);
        assert_eq!(concurrent_store.saves(), 0);

        // 3. Against a pre-warmed 200 OK cache (both implicit None->200 and explicit Some(200)):
        // preset 201 and 202 each preserve their status, run downstream, and keep the cached 200
        // entry intact.
        for set_default_ok in [false, true] {
            let store = RecordingStore::default();
            let calls = Arc::new(AtomicUsize::new(0));
            let service = Service::new(
                Router::with_path("status")
                    .hoop(outer_prepopulate)
                    .hoop(Cache::new(store.clone(), RequestIssuer::default()))
                    .get(NumberedStatusAwareHandler {
                        calls: calls.clone(),
                        set_default_ok,
                        barrier: None,
                    }),
            );

            let mut warm = TestClient::get("http://localhost/status")
                .send(&service)
                .await;
            assert_eq!(warm.status_code, Some(StatusCode::OK));
            assert_eq!(warm.take_string().await.unwrap(), "call-1");
            assert_eq!(store.saves(), 1);

            let mut res_201 = TestClient::get("http://localhost/status")
                .add_header("x-pre-status", "201", true)
                .send(&service)
                .await;
            assert_eq!(res_201.status_code, Some(StatusCode::CREATED));
            assert_eq!(res_201.take_string().await.unwrap(), "call-2");

            let mut res_202 = TestClient::get("http://localhost/status")
                .add_header("x-pre-status", "202", true)
                .send(&service)
                .await;
            assert_eq!(res_202.status_code, Some(StatusCode::ACCEPTED));
            assert_eq!(res_202.take_string().await.unwrap(), "call-3");

            let mut hit = TestClient::get("http://localhost/status")
                .send(&service)
                .await;
            assert_eq!(hit.status_code, Some(StatusCode::OK));
            assert_eq!(hit.take_string().await.unwrap(), "call-1");
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            assert_eq!(store.saves(), 1);
        }
    }

    #[tokio::test]
    async fn prepopulated_cookie_changes_bypass_private_cache_while_request_cookies_still_hit() {
        #[derive(Debug)]
        struct PrivateHandler {
            calls: Arc<AtomicUsize>,
            entered: Option<Arc<Notify>>,
            release: Option<Arc<Notify>>,
        }

        #[async_trait]
        impl Handler for PrivateHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if req.headers().contains_key("x-hold") {
                    if let Some(entered) = &self.entered {
                        entered.notify_one();
                    }
                    if let Some(release) = &self.release {
                        release.notified().await;
                    }
                }
                res.render(format!("private-{call}"));
            }
        }

        let store = RecordingStore::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let service = Service::new(
            Router::with_path("profile")
                .hoop(outer_prepopulate)
                .hoop(Cache::new(store.clone(), RequestIssuer::default()).cache_private(true))
                .get(PrivateHandler {
                    calls: calls.clone(),
                    entered: None,
                    release: None,
                }),
        );

        // 1. Normal `cache_private(true)` requests carrying an incoming `Cookie` header (even when
        // outer middleware inspects `req.cookies()` and `res.cookies()`) have `has_cookie_changes()
        // == false`, so the first request populates the cache and the second hits it!
        for _ in 0..2 {
            let mut res = TestClient::get("http://localhost/profile")
                .add_header(COOKIE, "sid=alice", true)
                .add_header("x-read-cookies", "1", true)
                .send(&service)
                .await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            assert!(!res.headers().contains_key(SET_COOKIE));
            assert_eq!(res.take_string().await.unwrap(), "private-1");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.saves(), 1);
        let loads_after_hit = store.loads();

        // 2. Outer `res.add_cookie(...)` against the pre-warmed `cache_private(true)` entry
        // bypasses lookup and storage, runs downstream, and preserves the outer `Set-Cookie`.
        let mut added = TestClient::get("http://localhost/profile")
            .add_header(COOKIE, "sid=alice", true)
            .add_header("x-add-cookie", "fresh-banner", true)
            .send(&service)
            .await;
        assert_eq!(added.status_code, Some(StatusCode::OK));
        assert_eq!(
            added.headers()[SET_COOKIE].to_str().unwrap(),
            "outer_notice=fresh-banner"
        );
        assert_eq!(added.take_string().await.unwrap(), "private-2");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(store.loads(), loads_after_hit);
        assert_eq!(store.saves(), 1);

        // 3. Outer `res.remove_cookie(...)` also bypasses the pre-warmed entry and emits the
        //    removal cookie.
        let mut removed = TestClient::get("http://localhost/profile")
            .add_header(COOKIE, "sid=alice", true)
            .add_header("x-remove-cookie", "sid", true)
            .send(&service)
            .await;
        assert_eq!(removed.status_code, Some(StatusCode::OK));
        let removal_header = removed.headers()[SET_COOKIE].to_str().unwrap();
        assert!(removal_header.starts_with("sid="));
        assert!(removal_header.contains("Max-Age=0"));
        assert_eq!(removed.take_string().await.unwrap(), "private-3");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(store.loads(), loads_after_hit);
        assert_eq!(store.saves(), 1);

        // 4. Subsequent normal `Cookie: sid=alice` request still hits the intact pre-warmed entry.
        let mut hit = TestClient::get("http://localhost/profile")
            .add_header(COOKIE, "sid=alice", true)
            .send(&service)
            .await;
        assert_eq!(hit.status_code, Some(StatusCode::OK));
        assert!(!hit.headers().contains_key(SET_COOKIE));
        assert_eq!(hit.take_string().await.unwrap(), "private-1");
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // 5. Concurrent check: while a cold `cache_private(true)` leader is in-flight, an arriving
        // request with outer `res.add_cookie(...)` does not join coalescing.
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let concurrent_calls = Arc::new(AtomicUsize::new(0));
        let router = Arc::new(
            Router::with_path("profile")
                .hoop(outer_prepopulate)
                .hoop(
                    Cache::new(RecordingStore::default(), RequestIssuer::default())
                        .cache_private(true),
                )
                .get(PrivateHandler {
                    calls: concurrent_calls.clone(),
                    entered: Some(entered.clone()),
                    release: Some(release.clone()),
                }),
        );
        let leader_router = router.clone();
        let leader = tokio::spawn(async move {
            let mut res = TestClient::get("http://localhost/profile")
                .add_header(COOKIE, "sid=alice", true)
                .add_header("x-hold", "1", true)
                .send(leader_router)
                .await;
            res.take_string().await.unwrap()
        });
        tokio::time::timeout(Duration::from_secs(3), entered.notified())
            .await
            .unwrap();

        let mut concurrent_cookie = tokio::time::timeout(
            Duration::from_secs(3),
            TestClient::get("http://localhost/profile")
                .add_header(COOKIE, "sid=alice", true)
                .add_header("x-add-cookie", "no-coalesce", true)
                .send(router),
        )
        .await
        .expect("outer cookie change must bypass in-flight leader");
        assert_eq!(
            concurrent_cookie.headers()[SET_COOKIE].to_str().unwrap(),
            "outer_notice=no-coalesce"
        );
        assert_eq!(concurrent_cookie.take_string().await.unwrap(), "private-2");

        release.notify_one();
        assert_eq!(leader.await.unwrap(), "private-1");
        assert_eq!(concurrent_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn request_issuer_default_preserves_raw_paths_and_normalize_path_is_collision_free() {
        #[handler]
        async fn item_echo(req: &mut Request, res: &mut Response) {
            let id = req.param::<String>("id").unwrap_or_default();
            res.render(format!("id={id}"));
        }

        #[handler]
        async fn dir_handler(req: &mut Request, res: &mut Response) {
            if req.uri().path().ends_with('/') {
                res.render("dir-index");
            } else {
                res.status_code(StatusCode::MOVED_PERMANENTLY);
                res.headers_mut()
                    .insert("location", "/dir/".parse().unwrap());
            }
        }

        #[handler]
        async fn tail_echo(req: &mut Request, res: &mut Response) {
            let rest = req.param::<String>("rest").unwrap_or_default();
            res.render(format!("rest={rest}"));
        }

        fn raw_get(raw_path: &str) -> Request {
            let mut req = Request::new();
            *req.uri_mut() = raw_path.parse().unwrap();
            req.add_header("host", "localhost", true).unwrap();
            req
        }

        // 1. Default `RequestIssuer::new()` preserves raw `req.uri().path()`, keeping
        // `/items/%2F` vs `/items/%252F` and `/dir` vs `/dir/` completely distinct.
        let default_issuer = RequestIssuer::new();
        assert!(!default_issuer.normalize_path);
        let depot = Depot::new();

        let mut slash_param = raw_get("/items/%2F");
        let mut pct_param = raw_get("/items/%252F");
        assert_ne!(
            default_issuer.issue(&mut slash_param, &depot).await,
            default_issuer.issue(&mut pct_param, &depot).await
        );

        let mut no_slash_dir = raw_get("/dir");
        let mut slash_dir = raw_get("/dir/");
        assert_ne!(
            default_issuer.issue(&mut no_slash_dir, &depot).await,
            default_issuer.issue(&mut slash_dir, &depot).await
        );

        // End-to-end Router + Cache verification for both default and `.normalize_path(true)`.
        for normalize in [false, true] {
            let cache = Cache::new(
                RecordingStore::default(),
                RequestIssuer::new().normalize_path(normalize),
            );
            let router = Router::new()
                .hoop(cache)
                .push(Router::with_path("items/{id}").get(item_echo))
                .push(Router::with_path("files/{**rest}").get(tail_echo))
                .push(Router::with_path("dir").get(dir_handler));
            let service = Service::new(router);

            let mut r1 = service.handle(raw_get("/items/%2F")).await;
            assert_eq!(r1.take_string().await.unwrap(), "id=/");

            let mut r2 = service.handle(raw_get("/items/%252F")).await;
            assert_eq!(
                r2.take_string().await.unwrap(),
                "id=%2F",
                "normalize={normalize}"
            );

            // Wire paths `/files/a/.` and `/files/a/%2e` capture `rest = "a"` (no trailing slash),
            // whereas `/files/a/` and `/files/a/./` capture `rest = "a/"`. They must never replay
            // across the trailing-slash boundary.
            let mut r_dot = service.handle(raw_get("/files/a/.")).await;
            assert_eq!(
                r_dot.take_string().await.unwrap(),
                "rest=a",
                "normalize={normalize}"
            );

            let mut r_enc_dot = service.handle(raw_get("/files/a/%2e")).await;
            assert_eq!(
                r_enc_dot.take_string().await.unwrap(),
                "rest=a",
                "normalize={normalize}"
            );

            let mut r_slash = service.handle(raw_get("/files/a/")).await;
            assert_eq!(
                r_slash.take_string().await.unwrap(),
                "rest=a/",
                "normalize={normalize}"
            );

            let mut r_dot_slash = service.handle(raw_get("/files/a/./")).await;
            assert_eq!(
                r_dot_slash.take_string().await.unwrap(),
                "rest=a/",
                "normalize={normalize}"
            );

            let r_dir = service.handle(raw_get("/dir")).await;
            assert_eq!(r_dir.status_code, Some(StatusCode::MOVED_PERMANENTLY));

            let mut r_dir_slash = service.handle(raw_get("/dir/")).await;
            assert_eq!(r_dir_slash.status_code, Some(StatusCode::OK));
            assert_eq!(r_dir_slash.take_string().await.unwrap(), "dir-index");
        }

        // 2. Opt-in `RequestIssuer::new().normalize_path(true)` folds equivalent segment
        // representations without colliding `%2F` vs `%252F`, `/dir` vs `/dir/`, or
        // `/files/a/.` vs `/files/a/`.
        let norm_issuer = RequestIssuer::new().normalize_path(true);
        assert!(norm_issuer.normalize_path);

        let mut base_item = raw_get("/items/%2F");
        let base_item_key = norm_issuer
            .issue(&mut base_item, &depot)
            .await
            .expect("normalized item key");

        for equivalent in [
            "/a/../items/%2F",
            "//items//%2F",
            "/%69tems/%2f",
            "/./items/%2F",
            "/items/%2F/.",
        ] {
            let mut req = raw_get(equivalent);
            assert_eq!(
                norm_issuer.issue(&mut req, &depot).await.as_deref(),
                Some(base_item_key.as_str()),
                "equivalent={equivalent}"
            );
        }

        let mut item_trailing_slash = raw_get("/items/%2F/");
        assert_ne!(
            norm_issuer
                .issue(&mut item_trailing_slash, &depot)
                .await
                .as_deref(),
            Some(base_item_key.as_str())
        );

        let mut double_encoded = raw_get("/items/%252F");
        assert_ne!(
            norm_issuer
                .issue(&mut double_encoded, &depot)
                .await
                .as_deref(),
            Some(base_item_key.as_str())
        );

        let mut root_a = raw_get("/");
        let mut root_b = raw_get("///");
        assert_eq!(
            norm_issuer.issue(&mut root_a, &depot).await,
            norm_issuer.issue(&mut root_b, &depot).await
        );

        let mut dir_no_slash = raw_get("/dir");
        let mut dir_with_slash = raw_get("/dir/");
        assert_ne!(
            norm_issuer.issue(&mut dir_no_slash, &depot).await,
            norm_issuer.issue(&mut dir_with_slash, &depot).await
        );

        for invalid in ["/%00/page", "/%ff/page"] {
            let mut req = Request::new();
            *req.uri_mut() = invalid.parse().unwrap();
            req.add_header("host", "localhost", true).unwrap();
            assert!(
                norm_issuer.issue(&mut req, &depot).await.is_none(),
                "invalid path {invalid} must never be cached"
            );
        }
        // Raw backslash in path (constructed via PathAndQuery / URI if parsed or checked directly):
        assert!(percent_decode_path_segment("%00").is_none());
        assert!(percent_decode_path_segment("%ff").is_none());
    }

    #[tokio::test]
    async fn cache_max_body_bytes_skips_oversized_responses_while_caching_smaller_ones() {
        #[handler]
        async fn sized_handler(req: &mut Request, res: &mut Response) {
            let len: usize = req.query("len").unwrap_or(8);
            res.render("x".repeat(len));
        }

        let store = RecordingStore::default();
        let cache = Cache::new(store.clone(), RequestIssuer::new()).max_body_bytes(16);
        let service = Service::new(Router::with_path("data").hoop(cache).get(sized_handler));

        // 16-byte body fits `max_body_bytes(16)` and is admitted into the store.
        for _ in 0..2 {
            let mut res = TestClient::get("http://localhost/data?len=16")
                .send(&service)
                .await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            assert_eq!(res.take_string().await.unwrap().len(), 16);
        }
        assert_eq!(store.saves(), 1);

        // 17-byte body exceeds `max_body_bytes(16)`: served intact, not stored.
        let mut big = TestClient::get("http://localhost/data?len=17")
            .send(&service)
            .await;
        assert_eq!(big.status_code, Some(StatusCode::OK));
        assert_eq!(big.take_string().await.unwrap().len(), 17);
        assert_eq!(store.saves(), 1);
    }

    #[tokio::test]
    async fn request_issuer_with_vary_header_isolates_private_cached_responses_per_user() {
        #[handler]
        async fn whoami(req: &mut Request, res: &mut Response) {
            let auth = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("anon");
            res.render(format!("hello:{auth}"));
        }

        let unvaried = RequestIssuer::new();
        assert!(!unvaried.is_private_scoped());

        let scoped_issuer =
            RequestIssuer::new().with_vary_header(salvo_core::http::header::AUTHORIZATION);
        assert!(scoped_issuer.is_private_scoped());

        let cache = Cache::new(RecordingStore::default(), scoped_issuer).cache_private(true);
        let service = Service::new(Router::with_path("me").hoop(cache).get(whoami));

        let mut alice = TestClient::get("http://localhost/me")
            .add_header("authorization", "Bearer alice-token", true)
            .send(&service)
            .await;
        assert_eq!(
            alice.take_string().await.unwrap(),
            "hello:Bearer alice-token"
        );

        let mut bob = TestClient::get("http://localhost/me")
            .add_header("authorization", "Bearer bob-token", true)
            .send(&service)
            .await;
        assert_eq!(bob.take_string().await.unwrap(), "hello:Bearer bob-token");

        // `Cache::new_private` with an unscoped `RequestIssuer` fails closed and refuses to
        // cache or leak authenticated or `Cache-Control: private` responses across users.
        #[handler]
        async fn private_header_only(req: &mut Request, res: &mut Response) {
            let user = req
                .headers()
                .get("x-account")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("anon");
            res.headers_mut().insert(
                salvo_core::http::header::CACHE_CONTROL,
                salvo_core::http::HeaderValue::from_static("private, max-age=60"),
            );
            res.render(format!("private:{user}"));
        }

        let unscoped_private_service = Service::new(
            Router::new()
                .hoop(Cache::new_private(
                    RecordingStore::default(),
                    RequestIssuer::new(),
                ))
                .push(Router::with_path("me").get(whoami))
                .push(Router::with_path("acct").get(private_header_only)),
        );
        let mut r1 = TestClient::get("http://localhost/me")
            .add_header("authorization", "Bearer alice", true)
            .send(&unscoped_private_service)
            .await;
        assert_eq!(r1.take_string().await.unwrap(), "hello:Bearer alice");
        let mut r2 = TestClient::get("http://localhost/me")
            .add_header("authorization", "Bearer bob", true)
            .send(&unscoped_private_service)
            .await;
        assert_eq!(r2.take_string().await.unwrap(), "hello:Bearer bob");

        let mut p1 = TestClient::get("http://localhost/acct")
            .add_header("x-account", "alice", true)
            .send(&unscoped_private_service)
            .await;
        assert_eq!(p1.take_string().await.unwrap(), "private:alice");
        let mut p2 = TestClient::get("http://localhost/acct")
            .add_header("x-account", "bob", true)
            .send(&unscoped_private_service)
            .await;
        assert_eq!(p2.take_string().await.unwrap(), "private:bob");

        // Pre-populated entries in a shared/persistent store must NEVER be replayed when
        // migrating from legacy `Cache::new(...).cache_private(true)` to `Cache::new_private`
        // — including authenticated responses (`whoami`) that carry NO `Set-Cookie` and NO
        // `Cache-Control: private` header when subsequently queried by an anonymous user!
        let shared_store = RecordingStore::default();
        let legacy_populate_service = Service::new(
            Router::new()
                .hoop(Cache::new(shared_store.clone(), RequestIssuer::new()).cache_private(true))
                .push(Router::with_path("me").get(whoami))
                .push(Router::with_path("acct").get(private_header_only)),
        );
        let mut seeded_auth = TestClient::get("http://localhost/me")
            .add_header("authorization", "fixture-user", true)
            .send(&legacy_populate_service)
            .await;
        assert_eq!(
            seeded_auth.take_string().await.unwrap(),
            "hello:fixture-user"
        );
        let mut seeded_priv = TestClient::get("http://localhost/acct")
            .add_header("x-account", "seeded-secret", true)
            .send(&legacy_populate_service)
            .await;
        assert_eq!(
            seeded_priv.take_string().await.unwrap(),
            "private:seeded-secret"
        );
        assert_eq!(shared_store.saves(), 2);

        let fail_closed_replay_service = Service::new(
            Router::new()
                .hoop(Cache::new_private(
                    shared_store.clone(),
                    RequestIssuer::new(),
                ))
                .push(Router::with_path("me").get(whoami))
                .push(Router::with_path("acct").get(private_header_only)),
        );
        let mut anon_lookup = TestClient::get("http://localhost/me")
            .send(&fail_closed_replay_service)
            .await;
        assert_eq!(
            anon_lookup.take_string().await.unwrap(),
            "hello:anon",
            "anonymous request under unscoped Cache::new_private must never read legacy authenticated entry lacking Cache-Control: private"
        );
        assert_eq!(
            shared_store.saves(),
            2,
            "unscoped Cache::new_private must completely bypass store reads and writes"
        );

        let mut unauthenticated_lookup = TestClient::get("http://localhost/acct")
            .add_header("x-account", "fresh-viewer", true)
            .send(&fail_closed_replay_service)
            .await;
        assert_eq!(
            unauthenticated_lookup.take_string().await.unwrap(),
            "private:fresh-viewer",
            "pre-existing private store entry must not be replayed under unscoped Cache::new_private"
        );
        assert_eq!(shared_store.saves(), 2);
    }
}
