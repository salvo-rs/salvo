#![cfg_attr(test, allow(clippy::unwrap_used))]
//! Rate limiting middleware for Salvo.
//!
//! This middleware protects your server from abuse by limiting the number of
//! requests a client can make within a specified time period. It's essential
//! for preventing denial-of-service attacks and ensuring fair resource usage.
//!
//! # Key Components
//!
//! | Component | Purpose |
//! |-----------|---------|
//! | [`RateIssuer`] | Identifies clients (by IP, user ID, API key, etc.) |
//! | [`QuotaGetter`] | Defines rate limits for each client |
//! | [`RateGuard`] | Implements the limiting algorithm |
//! | [`RateStore`] | Stores rate limit state |
//!
//! # Built-in Implementations
//!
//! ## Issuers
//! - [`RemoteIpIssuer`]: Identifies clients by their direct connection IP
//! - [`TrustedProxyIssuer`]: Honours `X-Forwarded-For` / `X-Real-IP` only when the request actually
//!   arrived from a configured proxy IP. **This is the safe choice for deployments behind a reverse
//!   proxy.**
//! - `ForwardedHeaderIssuer` (deprecated): Unconditionally trusts the forwarded headers, so a
//!   client that reaches the application directly can spoof its IP and bypass rate limiting — use
//!   [`TrustedProxyIssuer`] instead.
//!
//! ## Guards (Algorithms)
//! - `FixedGuard`: Fixed window algorithm (requires `fixed-guard` feature)
//! - `SlidingGuard`: Sliding window algorithm (requires `sliding-guard` feature)
//!
//! ## Stores
//! - [`MokaStore`]: In-memory store backed by moka (requires `moka-store` feature)
//!
//! # Example
//!
//! Basic rate limiting by IP address:
//!
//! ```ignore
//! use salvo_rate_limiter::{RateLimiter, RemoteIpIssuer, BasicQuota, FixedGuard, MokaStore};
//! use salvo_core::prelude::*;
//!
//! let limiter = RateLimiter::new(
//!     FixedGuard::default(),
//!     MokaStore::default(),
//!     RemoteIpIssuer,
//!     BasicQuota::per_minute(100),  // 100 requests per minute
//! );
//!
//! let router = Router::new()
//!     .hoop(limiter)
//!     .get(my_handler);
//! ```
//!
//! # Custom Quotas Per User
//!
//! Different users can have different rate limits:
//!
//! ```ignore
//! use salvo_rate_limiter::{QuotaGetter, BasicQuota};
//!
//! struct TieredQuota;
//! impl QuotaGetter<String> for TieredQuota {
//!     type Quota = BasicQuota;
//!     type Error = salvo_core::Error;
//!
//!     async fn get<Q>(&self, user_id: &Q) -> Result<Self::Quota, Self::Error>
//!     where
//!         String: std::borrow::Borrow<Q>,
//!         Q: std::hash::Hash + Eq + Sync,
//!     {
//!         // Premium users get higher limits
//!         if is_premium_user(user_id) {
//!             Ok(BasicQuota::per_minute(1000))
//!         } else {
//!             Ok(BasicQuota::per_minute(60))
//!         }
//!     }
//! }
//! ```
//!
//! # Response Headers
//!
//! Enable rate limit headers in responses with `.add_headers(true)`:
//!
//! - `X-RateLimit-Limit`: Maximum requests allowed
//! - `X-RateLimit-Remaining`: Requests remaining in current window
//! - `X-RateLimit-Reset`: Unix timestamp when the limit resets
//!
//! # HTTP Status
//!
//! When the limit is exceeded, returns `429 Too Many Requests` with a standard
//! `Retry-After` delay-seconds header.
//!
//! Read more: <https://salvo.rs>
#![doc(html_favicon_url = "https://salvo.rs/favicon-32x32.png")]
#![doc(html_logo_url = "https://salvo.rs/images/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::collections::HashSet;
use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};
use std::hash::Hash;
use std::net::IpAddr;

use salvo_core::handler::{Skipper, none_skipper};
use salvo_core::http::{HeaderValue, Request, Response, StatusCode, StatusError};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

mod quota;
pub use quota::{BasicQuota, CelledQuota, QuotaGetter};
use salvo_core::cfg_feature;

cfg_feature! {
    #![feature = "moka-store"]

    mod moka_store;
    pub use moka_store::MokaStore;
}

cfg_feature! {
    #![feature = "fixed-guard"]

    mod fixed_guard;
    pub use fixed_guard::FixedGuard;
}

cfg_feature! {
    #![feature = "sliding-guard"]

    mod sliding_guard;
    pub use sliding_guard::SlidingGuard;
}

/// Issues a rate-limit key for a request, identifying the subject being limited.
pub trait RateIssuer: Send + Sync + 'static {
    /// The key type that uniquely identifies a rate-limited subject (e.g. client IP, user id).
    type Key: Hash + Eq + Send + Sync + 'static;
    /// Issue a key identifying the rate-limited subject for this request.
    ///
    /// Returning `None` means the subject could not be identified: the
    /// [`RateLimiter`] handler then rejects the request with `400 Bad Request`
    /// (`"invalid identifier"`) and skips the rest of the chain. It does **not**
    /// let the request through unlimited, so an issuer that wants to exempt
    /// certain requests should pair the limiter with a [`Skipper`] instead.
    fn issue(
        &self,
        req: &mut Request,
        depot: &Depot,
    ) -> impl Future<Output = Option<Self::Key>> + Send;
}
impl<F, K> RateIssuer for F
where
    F: Fn(&mut Request, &Depot) -> Option<K> + Send + Sync + 'static,
    K: Hash + Eq + Send + Sync + 'static,
{
    type Key = K;
    async fn issue(&self, req: &mut Request, depot: &Depot) -> Option<Self::Key> {
        self(req, depot)
    }
}

/// Default IPv6 subnet prefix length (`/64`) used by [`SubnetIpIssuer::default`].
pub const DEFAULT_IPV6_SUBNET_PREFIX: u8 = 64;

/// Canonicalizes an [`IpAddr`] (mapping IPv4-mapped IPv6 `::ffff:a.b.c.d` to IPv4)
/// and masks global/unicast IPv6 addresses to `ipv6_prefix` bits (`1..=128`).
///
/// IPv4 addresses, IPv6 loopback (`::1`), and IPv6 unspecified (`::`) addresses
/// are returned in canonical form without subnet truncation. Masking IPv6 peers to
/// `/64` prevents a single client allocation from rotating across `2^64` interface
/// identifiers to evade rate limits or exhaust store capacity.
#[must_use]
pub fn mask_ip_prefix(ip: IpAddr, ipv6_prefix: u8) -> IpAddr {
    let ip = ip.to_canonical();
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) if v6.is_loopback() || v6.is_unspecified() => IpAddr::V6(v6),
        IpAddr::V6(v6) => {
            let prefix = ipv6_prefix.clamp(1, 128);
            if prefix >= 128 {
                IpAddr::V6(v6)
            } else {
                let bits = u128::from_be_bytes(v6.octets());
                let mask = u128::MAX << (128 - u32::from(prefix));
                IpAddr::V6(std::net::Ipv6Addr::from(bits & mask))
            }
        }
    }
}

/// Identify user by the direct connection IP address.
///
/// By default, global/unicast IPv6 addresses are masked to `/64` subnet prefixes
/// ([`DEFAULT_IPV6_SUBNET_PREFIX`]) so clients rotating SLAAC privacy addresses within a
/// single `/64` allocation share one rate-limit bucket and cannot exhaust store capacity,
/// while IPv4 addresses (`/32`), dual-stack IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`
/// canonicalized to IPv4), IPv6 loopback (`::1`), and unspecified (`::`) addresses retain
/// exact identity. Use [`RemoteIpIssuer::per_host`] (or `RemoteIpIssuer::with_ipv6_prefix(128)`)
/// when per-`/128` IPv6 host tracking is explicitly required.
///
/// # Security Note
///
/// This issuer uses `req.remote_addr()` which returns the IP of the direct
/// connection. When your application is behind a reverse proxy or load balancer,
/// this will be the proxy's IP, not the client's real IP.
///
/// For applications behind proxies, use [`TrustedProxyIssuer`] instead, which
/// extracts the client IP from headers like `X-Forwarded-For` or `X-Real-IP`,
/// but only when the request actually arrived from a configured proxy address —
/// so those headers cannot be forged by clients connecting directly.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoteIpIssuer;

impl RemoteIpIssuer {
    /// Creates a [`SubnetIpIssuer`] that masks IPv6 client addresses to
    /// `ipv6_prefix` bits (for example `64` for `/64` allocations or `128` for
    /// individual hosts) while canonicalizing IPv4-mapped IPv6 addresses.
    #[inline]
    #[must_use]
    pub const fn with_ipv6_prefix(ipv6_prefix: u8) -> SubnetIpIssuer {
        SubnetIpIssuer::new(ipv6_prefix)
    }

    /// Creates a [`SubnetIpIssuer`] that tracks individual IPv6 hosts at full `/128`
    /// precision rather than `/64` subnet granularity.
    #[inline]
    #[must_use]
    pub const fn per_host() -> SubnetIpIssuer {
        SubnetIpIssuer::new(128)
    }
}

impl RateIssuer for RemoteIpIssuer {
    type Key = IpAddr;
    async fn issue(&self, req: &mut Request, _depot: &Depot) -> Option<Self::Key> {
        req.remote_addr()
            .ip()
            .map(|ip| mask_ip_prefix(ip, DEFAULT_IPV6_SUBNET_PREFIX))
    }
}

/// Identifies clients by their direct connection IP address while grouping IPv6
/// addresses by subnet prefix (default `/64`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubnetIpIssuer {
    ipv6_prefix: u8,
}

impl Default for SubnetIpIssuer {
    #[inline]
    fn default() -> Self {
        Self::new(DEFAULT_IPV6_SUBNET_PREFIX)
    }
}

impl SubnetIpIssuer {
    /// Creates a new `SubnetIpIssuer` masking IPv6 addresses to `ipv6_prefix` bits
    /// (clamped to `1..=128`).
    #[inline]
    #[must_use]
    pub const fn new(ipv6_prefix: u8) -> Self {
        Self {
            ipv6_prefix: if ipv6_prefix < 1 {
                1
            } else if ipv6_prefix > 128 {
                128
            } else {
                ipv6_prefix
            },
        }
    }

    /// Returns the configured IPv6 prefix length in bits.
    #[inline]
    #[must_use]
    pub const fn ipv6_prefix(&self) -> u8 {
        self.ipv6_prefix
    }
}

impl RateIssuer for SubnetIpIssuer {
    type Key = IpAddr;
    async fn issue(&self, req: &mut Request, _depot: &Depot) -> Option<Self::Key> {
        req.remote_addr()
            .ip()
            .map(|ip| mask_ip_prefix(ip, self.ipv6_prefix))
    }
}

/// Identifies a client by an IP extracted from forwarded-header trust, in this
/// order:
///
/// 1. `X-Forwarded-For` (first entry in the comma-separated list)
/// 2. `X-Real-IP`
/// 3. Falls back to `remote_addr()` if neither header is present
///
/// # Security Warning
///
/// **Only use this issuer when your application is behind a TRUSTED proxy.**
///
/// If clients can connect directly to your application (bypassing the proxy),
/// they can forge these headers to:
/// - Bypass rate limiting by spoofing different IP addresses
/// - Impersonate other users
///
/// Ensure your proxy is configured to:
/// - Overwrite (not append to) the `X-Forwarded-For` header
/// - Block direct connections to your application
///
/// For deployments that might also accept direct connections, use
/// [`TrustedProxyIssuer`] instead — it only honours the forwarded headers when
/// the request actually arrived from a configured proxy address.
///
/// Migrating: [`TrustedProxyIssuer::new`] takes the set of proxy addresses your
/// deployment actually uses, e.g.
/// `TrustedProxyIssuer::new(["10.0.0.1".parse::<IpAddr>().unwrap()])`.
#[derive(Debug, Clone, Copy, Default)]
#[deprecated(
    since = "0.94.0",
    note = "unconditionally trusts client-controlled forwarded headers, letting direct \
            connections spoof their IP and bypass rate limiting; use `TrustedProxyIssuer` \
            (verifies the request came from a configured proxy) or `RemoteIpIssuer` instead"
)]
pub struct ForwardedHeaderIssuer;

#[allow(deprecated)]
impl ForwardedHeaderIssuer {
    /// Create a new `ForwardedHeaderIssuer`.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[allow(deprecated)]
impl RateIssuer for ForwardedHeaderIssuer {
    type Key = IpAddr;

    async fn issue(&self, req: &mut Request, _depot: &Depot) -> Option<Self::Key> {
        extract_forwarded_ip(req).or_else(|| req.remote_addr().ip())
    }
}

/// Identify the client IP only when the request arrived from a trusted proxy.
///
/// `TrustedProxyIssuer` is the proxy-aware counterpart to [`ForwardedHeaderIssuer`].
/// It consults `X-Forwarded-For` and `X-Real-IP` **only** when the direct
/// connection IP (`req.remote_addr()`) matches one of the trusted proxy
/// addresses supplied at construction time. For requests coming from any
/// other source it ignores those headers and returns the direct connection
/// IP, so a client that connects to the application directly cannot forge
/// `X-Forwarded-For` to bypass rate limiting.
/// Repeated `X-Forwarded-For` fields form one ordered chain. A malformed hop
/// encountered before a client address ends that chain's trust and falls back
/// to the direct connection IP rather than consulting addresses to its left.
///
/// By default, resolved IPv6 client addresses (whether extracted from trusted forwarded
/// headers or from `req.remote_addr()`) are masked to `/64` subnet prefixes
/// ([`DEFAULT_IPV6_SUBNET_PREFIX`]) so clients rotating SLAAC privacy addresses within a
/// single `/64` allocation share one rate-limit bucket, matching [`RemoteIpIssuer`]. Use
/// [`TrustedProxyIssuer::per_host`] (or `.ipv6_prefix(128)`) when exact `/128` IPv6 host
/// tracking is required.
///
/// # When to use it
///
/// - Your application is normally reachable only through a reverse proxy / load balancer (nginx,
///   Cloudflare, ELB, etc.), and that proxy rewrites the forwarded headers.
/// - You cannot guarantee that **direct** connections to the application are impossible — for
///   example a developer port-forward, a misrouted firewall rule, or a cloud security-group
///   regression would briefly expose it. With [`ForwardedHeaderIssuer`] those direct connections
///   would let any client spoof their source IP; with `TrustedProxyIssuer` the spoofed header is
///   silently ignored.
///
/// # Example
///
/// ```ignore
/// use std::net::IpAddr;
/// use salvo_rate_limiter::{RateLimiter, TrustedProxyIssuer, BasicQuota, FixedGuard, MokaStore};
///
/// let limiter = RateLimiter::new(
///     FixedGuard::default(),
///     MokaStore::default(),
///     TrustedProxyIssuer::new([
///         "10.0.0.5".parse::<IpAddr>().unwrap(),
///         "10.0.0.6".parse::<IpAddr>().unwrap(),
///     ]),
///     BasicQuota::per_minute(100),
/// );
/// ```
#[derive(Debug, Clone)]
pub struct TrustedProxyIssuer {
    trusted_proxies: HashSet<IpAddr>,
    ipv6_prefix: u8,
}

impl Default for TrustedProxyIssuer {
    #[inline]
    fn default() -> Self {
        Self {
            trusted_proxies: HashSet::new(),
            ipv6_prefix: DEFAULT_IPV6_SUBNET_PREFIX,
        }
    }
}

impl TrustedProxyIssuer {
    /// Create a `TrustedProxyIssuer` that only honours forwarded headers
    /// for requests coming from one of the given proxy addresses, masking
    /// resolved IPv6 client addresses to `/64` subnets by default.
    ///
    /// An empty proxy list makes the issuer behave like [`RemoteIpIssuer`] —
    /// no header is ever trusted.
    #[must_use]
    pub fn new<I, A>(trusted_proxies: I) -> Self
    where
        I: IntoIterator<Item = A>,
        A: Into<IpAddr>,
    {
        Self {
            // A dual-stack listener reports an IPv4 peer as an IPv4-mapped
            // IPv6 address, so addresses are compared in canonical form.
            trusted_proxies: trusted_proxies
                .into_iter()
                .map(|addr| addr.into().to_canonical())
                .collect(),
            ipv6_prefix: DEFAULT_IPV6_SUBNET_PREFIX,
        }
    }

    /// Mask resolved IPv6 client addresses to `prefix` bits (`1..=128`, default `64`)
    /// so rotating SLAAC/privacy addresses within the same IPv6 subnet share a single
    /// rate-limit bucket.
    #[inline]
    #[must_use]
    pub fn ipv6_prefix(mut self, prefix: u8) -> Self {
        self.ipv6_prefix = prefix.clamp(1, 128);
        self
    }

    /// Track individual IPv6 hosts at full `/128` precision rather than `/64` subnet
    /// granularity.
    #[inline]
    #[must_use]
    pub fn per_host(self) -> Self {
        self.ipv6_prefix(128)
    }

    /// Returns true if the given IP is one of the configured proxies.
    ///
    /// An IPv4-mapped IPv6 address is treated as the IPv4 address it maps.
    #[must_use]
    pub fn is_trusted(&self, addr: &IpAddr) -> bool {
        self.trusted_proxies.contains(&addr.to_canonical())
    }
}

impl RateIssuer for TrustedProxyIssuer {
    type Key = IpAddr;

    async fn issue(&self, req: &mut Request, _depot: &Depot) -> Option<Self::Key> {
        let remote_ip = req.remote_addr().ip().map(|ip| ip.to_canonical());
        let resolved = if let Some(remote_ip) = remote_ip
            && self.is_trusted(&remote_ip)
            && let Some(forwarded) =
                extract_client_ip_via_trusted_proxies(req, &self.trusted_proxies)
        {
            Some(forwarded.to_canonical())
        } else {
            remote_ip
        };
        resolved.map(|ip| mask_ip_prefix(ip, self.ipv6_prefix))
    }
}

/// Determine the real client IP for a request that arrived through a trusted proxy.
///
/// `X-Forwarded-For` is appended left-to-right (`client, proxy1, proxy2`), so the
/// untrusted client address is found by scanning **right-to-left** and returning the
/// first entry that is not itself a trusted proxy. Taking the leftmost value (as the
/// legacy [`ForwardedHeaderIssuer`] does) would let a client spoof its address by
/// pre-populating the header before it reaches the trusted proxy.
fn extract_client_ip_via_trusted_proxies(
    req: &Request,
    trusted: &HashSet<IpAddr>,
) -> Option<IpAddr> {
    // Field lines are ordered parts of the same list. Start with the last
    // field, otherwise a client-controlled first field can hide the real peer
    // address appended by a trusted proxy in a later field.
    let mut saw_xff = false;
    for xff in req.headers().get_all("x-forwarded-for").iter().rev() {
        saw_xff = true;
        let xff_str = xff.to_str().ok()?;
        for part in xff_str.rsplit(',') {
            // Never cross an unknown hop to select a spoofable value further
            // left, or fall back to another forwarded header after a broken chain.
            let ip = part.trim().parse::<IpAddr>().ok()?.to_canonical();
            if !trusted.contains(&ip) {
                return Some(ip);
            }
        }
    }

    if saw_xff {
        return None;
    }

    // No usable forwarded address; fall back to the last `X-Real-IP` set by the trusted proxy.
    if let Some(real_ip) = req.headers().get_all("x-real-ip").iter().next_back()
        && let Ok(real_ip_str) = real_ip.to_str()
        && let Ok(ip) = real_ip_str.trim().parse::<IpAddr>()
    {
        let ip = ip.to_canonical();
        if !trusted.contains(&ip) {
            return Some(ip);
        }
    }

    None
}

/// Parse the first usable IP out of `X-Forwarded-For` / `X-Real-IP`.
///
/// Returns `None` if neither header is present or parseable.
fn extract_forwarded_ip(req: &Request) -> Option<IpAddr> {
    // Try X-Forwarded-For header first (common with most reverse proxies)
    if let Some(xff) = req.headers().get("x-forwarded-for")
        && let Ok(xff_str) = xff.to_str()
    {
        // X-Forwarded-For can contain multiple IPs: "client, proxy1, proxy2"
        // The first one is the original client IP
        if let Some(first_ip) = xff_str.split(',').next()
            && let Ok(ip) = first_ip.trim().parse::<IpAddr>()
        {
            return Some(ip);
        }
    }

    // Try X-Real-IP header (used by nginx)
    if let Some(real_ip) = req.headers().get("x-real-ip")
        && let Ok(real_ip_str) = real_ip.to_str()
        && let Ok(ip) = real_ip_str.trim().parse::<IpAddr>()
    {
        return Some(ip);
    }

    None
}

/// `RateGuard` is strategy to verify is the request exceeded quota
pub trait RateGuard: Clone + Send + Sync + 'static {
    /// The quota for the rate limit.
    type Quota: Clone + Send + Sync + 'static;
    /// Verify is current request exceed the quota.
    fn verify(&mut self, quota: &Self::Quota) -> impl Future<Output = bool> + Send;

    /// Returns the remaining quota.
    fn remaining(&self, quota: &Self::Quota) -> impl Future<Output = usize> + Send;

    /// Unix timestamp when quota next becomes available.
    fn reset(&self, quota: &Self::Quota) -> impl Future<Output = i64> + Send;

    /// Unix timestamp through which stores should keep this guard's state.
    /// Sliding windows can have newer requests still counted after the first reset.
    fn retain_until(&self, quota: &Self::Quota) -> impl Future<Output = i64> + Send {
        self.reset(quota)
    }

    /// Returns the limit.
    fn limit(&self, quota: &Self::Quota) -> impl Future<Output = usize> + Send;
}

/// Result of a rate limit verification.
#[derive(Debug, Clone)]
pub struct RateLimitState<G> {
    /// Whether the current request is allowed.
    pub allowed: bool,
    /// The guard state after verification.
    pub guard: G,
}

/// `RateStore` is used to store rate limit data.
pub trait RateStore: Send + Sync + 'static {
    /// Error type for RateStore.
    type Error: StdError;
    /// Key
    type Key: Hash + Eq + Send + Sync + Clone + 'static;
    /// Saved guard.
    type Guard: RateGuard;

    /// Atomically verify and update the guard for the given key.
    ///
    /// Store implementations should keep loading the current guard, calling
    /// [`RateGuard::verify`], and saving the updated guard in the same atomic
    /// domain for each key.
    fn verify_guard(
        &self,
        key: Self::Key,
        refer: &Self::Guard,
        quota: &<Self::Guard as RateGuard>::Quota,
    ) -> impl Future<Output = Result<RateLimitState<Self::Guard>, Self::Error>> + Send;
}

/// `RateLimiter` is the main struct to used limit user request.
pub struct RateLimiter<G, S, I, Q> {
    guard: G,
    store: S,
    issuer: I,
    quota_getter: Q,
    add_headers: bool,
    skipper: Box<dyn Skipper>,
}
impl<G, S, I, Q> Debug for RateLimiter<G, S, I, Q>
where
    G: Debug,
    S: Debug,
    I: Debug,
    Q: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimiter")
            .field("guard", &self.guard)
            .field("store", &self.store)
            .field("issuer", &self.issuer)
            .field("quota_getter", &self.quota_getter)
            .field("add_headers", &self.add_headers)
            .finish()
    }
}

impl<G: RateGuard, S: RateStore, I: RateIssuer, P: QuotaGetter<I::Key>> RateLimiter<G, S, I, P> {
    /// Create a new `RateLimiter`
    #[inline]
    #[must_use]
    pub fn new(guard: G, store: S, issuer: I, quota_getter: P) -> Self {
        Self {
            guard,
            store,
            issuer,
            quota_getter,
            add_headers: false,
            skipper: Box::new(none_skipper),
        }
    }

    /// Sets the [`Skipper`] used to bypass rate limiting for matching requests.
    #[inline]
    #[must_use]
    pub fn skipper(mut self, skipper: impl Skipper) -> Self {
        self.skipper = Box::new(skipper);
        self
    }

    /// Sets `add_headers` and returns new `RateLimiter`.
    /// If `add_headers` is true, the rate limit headers will be added to the response.
    #[inline]
    #[must_use]
    pub fn add_headers(mut self, add_headers: bool) -> Self {
        self.add_headers = add_headers;
        self
    }
}

#[async_trait]
impl<G, S, I, P> Handler for RateLimiter<G, S, I, P>
where
    G: RateGuard<Quota = P::Quota>,
    S: RateStore<Key = I::Key, Guard = G>,
    P: QuotaGetter<I::Key>,
    I: RateIssuer,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        if self.skipper.skipped(req, depot) {
            return;
        }
        let Some(key) = self.issuer.issue(req, depot).await else {
            res.render(StatusError::bad_request().brief("invalid identifier"));
            ctrl.skip_rest();
            return;
        };
        let quota = match self.quota_getter.get(&key).await {
            Ok(quota) => quota,
            Err(e) => {
                tracing::error!(error = ?e, "rate limiter error: {}", e);
                res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
                ctrl.skip_rest();
                return;
            }
        };
        let state = match self.store.verify_guard(key, &self.guard, &quota).await {
            Ok(state) => state,
            Err(e) => {
                tracing::error!(error = ?e, "rate limiter error: {}", e);
                res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
                ctrl.skip_rest();
                return;
            }
        };
        let guard = state.guard;
        let verified = state.allowed;

        let reset = if self.add_headers || !verified {
            Some(guard.reset(&quota).await)
        } else {
            None
        };

        if self.add_headers {
            res.headers_mut().insert(
                "X-RateLimit-Limit",
                HeaderValue::from(guard.limit(&quota).await as u64),
            );
            res.headers_mut().insert(
                "X-RateLimit-Remaining",
                HeaderValue::from(guard.remaining(&quota).await as u64),
            );
            res.headers_mut()
                .insert("X-RateLimit-Reset", HeaderValue::from(reset.unwrap_or(0)));
        }
        if !verified {
            let now = jiff::Timestamp::now().as_second();
            let retry_after = reset.unwrap_or(now).saturating_sub(now).max(1) as u64;
            res.headers_mut()
                .entry(salvo_core::http::header::RETRY_AFTER)
                .or_insert_with(|| HeaderValue::from(retry_after));
            res.status_code(StatusCode::TOO_MANY_REQUESTS);
            ctrl.skip_rest();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::LazyLock;

    use salvo_core::Error;
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};

    use super::*;

    struct UserIssuer;
    impl RateIssuer for UserIssuer {
        type Key = String;
        async fn issue(&self, req: &mut Request, _depot: &Depot) -> Option<Self::Key> {
            req.query::<Self::Key>("user")
        }
    }

    struct MissingIssuer;
    impl RateIssuer for MissingIssuer {
        type Key = String;

        async fn issue(&self, _req: &mut Request, _depot: &Depot) -> Option<Self::Key> {
            None
        }
    }

    #[handler]
    async fn limited() -> &'static str {
        "Limited page"
    }

    #[tokio::test]
    async fn test_fixed_dynamic_quota() {
        static USER_QUOTAS: LazyLock<HashMap<String, BasicQuota>> = LazyLock::new(|| {
            let mut map = HashMap::new();
            map.insert("user1".into(), BasicQuota::per_second(1));
            map.insert("user2".into(), BasicQuota::set_seconds(1, 5));
            map
        });

        struct CustomQuotaGetter;
        impl QuotaGetter<String> for CustomQuotaGetter {
            type Quota = BasicQuota;
            type Error = Error;

            async fn get<Q>(&self, key: &Q) -> Result<Self::Quota, Self::Error>
            where
                String: std::borrow::Borrow<Q>,
                Q: Hash + Eq + Sync,
            {
                USER_QUOTAS
                    .get(key)
                    .cloned()
                    .ok_or_else(|| Error::other("user not found"))
            }
        }
        let limiter = RateLimiter::new(
            FixedGuard::default(),
            MokaStore::default(),
            UserIssuer,
            CustomQuotaGetter,
        );
        let router = Router::new().push(Router::with_path("limited").hoop(limiter).get(limited));
        let service = Service::new(router);

        let mut response = TestClient::get("http://127.0.0.1:8698/limited?user=user1")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "Limited page");

        let response = TestClient::get("http://127.0.0.1:8698/limited?user=user1")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::TOO_MANY_REQUESTS));
        let retry_after: u64 = response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(retry_after >= 1);

        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

        let mut response = TestClient::get("http://127.0.0.1:8698/limited?user=user1")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "Limited page");

        let mut response = TestClient::get("http://127.0.0.1:8698/limited?user=user2")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "Limited page");

        let response = TestClient::get("http://127.0.0.1:8698/limited?user=user2")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::TOO_MANY_REQUESTS));

        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

        let response = TestClient::get("http://127.0.0.1:8698/limited?user=user2")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::TOO_MANY_REQUESTS));

        tokio::time::sleep(tokio::time::Duration::from_secs(6)).await;

        let mut response = TestClient::get("http://127.0.0.1:8698/limited?user=user2")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "Limited page");
    }

    #[tokio::test]
    async fn test_sliding_dynamic_quota() {
        static USER_QUOTAS: LazyLock<HashMap<String, CelledQuota>> = LazyLock::new(|| {
            let mut map = HashMap::new();
            map.insert("user1".into(), CelledQuota::per_second(1, 1));
            map.insert("user2".into(), CelledQuota::set_seconds(1, 1, 5));
            map
        });

        struct CustomQuotaGetter;
        impl QuotaGetter<String> for CustomQuotaGetter {
            type Quota = CelledQuota;
            type Error = Error;

            async fn get<Q>(&self, key: &Q) -> Result<Self::Quota, Self::Error>
            where
                String: std::borrow::Borrow<Q>,
                Q: Hash + Eq + Sync,
            {
                USER_QUOTAS
                    .get(key)
                    .cloned()
                    .ok_or_else(|| Error::other("user not found"))
            }
        }
        let limiter = RateLimiter::new(
            SlidingGuard::default(),
            MokaStore::default(),
            UserIssuer,
            CustomQuotaGetter,
        );
        let router = Router::new().push(Router::with_path("limited").hoop(limiter).get(limited));
        let service = Service::new(router);

        let mut response = TestClient::get("http://127.0.0.1:8698/limited?user=user1")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "Limited page");

        let response = TestClient::get("http://127.0.0.1:8698/limited?user=user1")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::TOO_MANY_REQUESTS));
        let retry_after: u64 = response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(retry_after >= 1);

        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

        let mut response = TestClient::get("http://127.0.0.1:8698/limited?user=user1")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "Limited page");

        let mut response = TestClient::get("http://127.0.0.1:8698/limited?user=user2")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "Limited page");

        let response = TestClient::get("http://127.0.0.1:8698/limited?user=user2")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::TOO_MANY_REQUESTS));

        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

        let response = TestClient::get("http://127.0.0.1:8698/limited?user=user2")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::TOO_MANY_REQUESTS));

        tokio::time::sleep(tokio::time::Duration::from_secs(6)).await;

        let mut response = TestClient::get("http://127.0.0.1:8698/limited?user=user2")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "Limited page");
    }

    #[tokio::test]
    async fn test_missing_identifier_renders_consistent_message() {
        let limiter = RateLimiter::new(
            FixedGuard::default(),
            MokaStore::default(),
            MissingIssuer,
            BasicQuota::per_second(1),
        );
        let router = Router::new().push(Router::with_path("limited").hoop(limiter).get(limited));
        let service = Service::new(router);

        let mut response = TestClient::get("http://127.0.0.1:8698/limited")
            .send(&service)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(
            response
                .take_string()
                .await
                .unwrap()
                .contains("invalid identifier")
        );
    }

    // Tests for RemoteIpIssuer
    #[test]
    fn test_remote_ip_issuer_debug() {
        let issuer = RemoteIpIssuer;
        let debug_str = format!("{issuer:?}");
        assert!(debug_str.contains("RemoteIpIssuer"));
    }

    // Tests for TrustedProxyIssuer

    fn make_req_from_proxy(proxy_ip: &str, xff: Option<&str>, real_ip: Option<&str>) -> Request {
        use std::net::SocketAddr as StdSocketAddr;

        let mut req = TestClient::get("http://example.test/").build();
        if let Some(xff) = xff {
            req.headers_mut()
                .insert("x-forwarded-for", xff.parse().unwrap());
        }
        if let Some(real_ip) = real_ip {
            req.headers_mut()
                .insert("x-real-ip", real_ip.parse().unwrap());
        }
        let proxy: StdSocketAddr = format!("{proxy_ip}:443").parse().unwrap();
        *req.remote_addr_mut() = proxy.into();
        req
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_ignores_xff_from_untrusted_remote() {
        let issuer = TrustedProxyIssuer::new(["10.0.0.5".parse::<IpAddr>().unwrap()]);
        let mut req = make_req_from_proxy("203.0.113.10", Some("198.51.100.7"), None);
        let depot = Depot::new();

        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "203.0.113.10".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_uses_xff_from_trusted_remote() {
        let issuer = TrustedProxyIssuer::new(["10.0.0.5".parse::<IpAddr>().unwrap()]);
        let mut req = make_req_from_proxy("10.0.0.5", Some("198.51.100.7, 10.0.0.5"), None);
        let depot = Depot::new();

        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "198.51.100.7".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_falls_back_to_remote_when_headers_missing() {
        let issuer = TrustedProxyIssuer::new(["10.0.0.5".parse::<IpAddr>().unwrap()]);
        let mut req = make_req_from_proxy("10.0.0.5", None, None);
        let depot = Depot::new();

        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "10.0.0.5".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_uses_x_real_ip_from_trusted_remote() {
        let issuer = TrustedProxyIssuer::new(["10.0.0.5".parse::<IpAddr>().unwrap()]);
        let mut req = make_req_from_proxy("10.0.0.5", None, Some("203.0.113.42"));
        let depot = Depot::new();

        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "203.0.113.42".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_ignores_spoofed_leftmost_xff() {
        // A client spoofs `X-Forwarded-For: 1.2.3.4` before reaching the trusted
        // proxy, which appends the real peer address. The issuer must return the
        // real client (rightmost non-trusted), not the spoofed leftmost value.
        let issuer = TrustedProxyIssuer::new(["10.0.0.5".parse::<IpAddr>().unwrap()]);
        let mut req = make_req_from_proxy("10.0.0.5", Some("1.2.3.4, 198.51.100.7"), None);
        let depot = Depot::new();

        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "198.51.100.7".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_skips_chained_trusted_proxies() {
        // Two trusted proxies in the chain: both must be skipped right-to-left.
        let issuer = TrustedProxyIssuer::new([
            "10.0.0.5".parse::<IpAddr>().unwrap(),
            "10.0.0.6".parse::<IpAddr>().unwrap(),
        ]);
        let mut req =
            make_req_from_proxy("10.0.0.6", Some("198.51.100.7, 10.0.0.5, 10.0.0.6"), None);
        let depot = Depot::new();

        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "198.51.100.7".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn test_trusted_proxy_issuer_empty_proxies_never_trusts_forwarded_headers() {
        let issuer = TrustedProxyIssuer::new(std::iter::empty::<IpAddr>());
        let probe: IpAddr = "10.0.0.5".parse().unwrap();
        assert!(!issuer.is_trusted(&probe));
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_canonicalizes_ipv4_mapped_keys() {
        let issuer = TrustedProxyIssuer::new(["10.0.0.5".parse::<IpAddr>().unwrap()]);
        let depot = Depot::new();

        // Forwarded IPv4-mapped IPv6 address must canonicalize to IPv4.
        let mut req = make_req_from_proxy("[::ffff:10.0.0.5]", Some("::ffff:198.51.100.7"), None);
        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "198.51.100.7".parse::<IpAddr>().unwrap());
        assert!(ip.is_ipv4());

        // Direct IPv4-mapped IPv6 remote_ip fallback must also canonicalize to IPv4.
        let mut direct_req = make_req_from_proxy("[::ffff:203.0.113.10]", None, None);
        let direct_ip = issuer.issue(&mut direct_req, &depot).await.expect("ip");
        assert_eq!(direct_ip, "203.0.113.10".parse::<IpAddr>().unwrap());
        assert!(direct_ip.is_ipv4());
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_does_not_fall_back_to_x_real_ip_when_xff_present() {
        // When X-Forwarded-For is present and contains only trusted proxies, do not fall back
        // to X-Real-IP (which could be spoofed by the client); fall back to remote_ip instead.
        let issuer = TrustedProxyIssuer::new(["10.0.0.5".parse::<IpAddr>().unwrap()]);
        let mut req = make_req_from_proxy("10.0.0.5", Some("10.0.0.5"), Some("198.51.100.99"));
        let depot = Depot::new();

        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "10.0.0.5".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn test_trusted_proxy_issuer_uses_last_x_real_ip_and_rejects_trusted_x_real_ip() {
        let issuer = TrustedProxyIssuer::new([
            "10.0.0.5".parse::<IpAddr>().unwrap(),
            "10.0.0.6".parse::<IpAddr>().unwrap(),
        ]);
        let depot = Depot::new();

        // Multiple X-Real-IP headers: take the last one (appended by the proxy) and canonicalize.
        let mut req = make_req_from_proxy("10.0.0.5", None, None);
        req.headers_mut()
            .append("x-real-ip", "1.2.3.4".parse().unwrap());
        req.headers_mut()
            .append("x-real-ip", "::ffff:203.0.113.42".parse().unwrap());
        let ip = issuer.issue(&mut req, &depot).await.expect("ip");
        assert_eq!(ip, "203.0.113.42".parse::<IpAddr>().unwrap());
        assert!(ip.is_ipv4());

        // If the last X-Real-IP is itself a trusted proxy, reject it and fall back to remote_ip.
        let mut trusted_real_ip_req = make_req_from_proxy("10.0.0.5", None, None);
        trusted_real_ip_req
            .headers_mut()
            .append("x-real-ip", "203.0.113.42".parse().unwrap());
        trusted_real_ip_req
            .headers_mut()
            .append("x-real-ip", "::ffff:10.0.0.6".parse().unwrap());
        let ip = issuer
            .issue(&mut trusted_real_ip_req, &depot)
            .await
            .expect("ip");
        assert_eq!(ip, "10.0.0.5".parse::<IpAddr>().unwrap());
    }

    #[tokio::test]
    async fn remote_ip_issuer_canonicalizes_ipv4_mapped_ipv6_addresses() {
        use std::net::SocketAddr as StdSocketAddr;

        let depot = Depot::new();
        let mut req_v4 = TestClient::get("http://example.test/").build();
        *req_v4.remote_addr_mut() = "127.0.0.1:12345".parse::<StdSocketAddr>().unwrap().into();

        let mut req_mapped = TestClient::get("http://example.test/").build();
        *req_mapped.remote_addr_mut() = "[::ffff:127.0.0.1]:12345"
            .parse::<StdSocketAddr>()
            .unwrap()
            .into();

        let key_v4 = RemoteIpIssuer.issue(&mut req_v4, &depot).await.unwrap();
        let key_mapped = RemoteIpIssuer.issue(&mut req_mapped, &depot).await.unwrap();
        assert_eq!(key_v4, "127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(key_v4, key_mapped);
        assert!(key_mapped.is_ipv4());
    }

    #[tokio::test]
    async fn subnet_ip_issuer_and_trusted_proxy_ipv6_prefix_group_rotating_slaac_hosts() {
        use std::net::SocketAddr as StdSocketAddr;

        assert_eq!(
            mask_ip_prefix("2001:db8:abcd:1234:5678:9abc:def0:1".parse().unwrap(), 64),
            "2001:db8:abcd:1234::".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            mask_ip_prefix("::1".parse().unwrap(), 64),
            "::1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            mask_ip_prefix("::ffff:198.51.100.7".parse().unwrap(), 64),
            "198.51.100.7".parse::<IpAddr>().unwrap()
        );

        let depot = Depot::new();
        let subnet_issuer = RemoteIpIssuer::with_ipv6_prefix(64);
        assert_eq!(subnet_issuer, SubnetIpIssuer::default());
        assert_eq!(subnet_issuer.ipv6_prefix(), 64);

        let mut req_a = TestClient::get("http://example.test/").build();
        *req_a.remote_addr_mut() = "[2001:db8:1111:2222::1]:443"
            .parse::<StdSocketAddr>()
            .unwrap()
            .into();
        let mut req_b = TestClient::get("http://example.test/").build();
        *req_b.remote_addr_mut() = "[2001:db8:1111:2222:dead:beef:cafe:9999]:443"
            .parse::<StdSocketAddr>()
            .unwrap()
            .into();
        let mut req_other_subnet = TestClient::get("http://example.test/").build();
        *req_other_subnet.remote_addr_mut() = "[2001:db8:1111:2223::1]:443"
            .parse::<StdSocketAddr>()
            .unwrap()
            .into();

        let bucket_a = subnet_issuer.issue(&mut req_a, &depot).await.unwrap();
        let bucket_b = subnet_issuer.issue(&mut req_b, &depot).await.unwrap();
        let bucket_other = subnet_issuer
            .issue(&mut req_other_subnet, &depot)
            .await
            .unwrap();
        assert_eq!(bucket_a, "2001:db8:1111:2222::".parse::<IpAddr>().unwrap());
        assert_eq!(bucket_a, bucket_b);
        assert_ne!(bucket_a, bucket_other);

        // `RemoteIpIssuer` also groups `/64` IPv6 peers by default, while
        // `RemoteIpIssuer::per_host()` opts into exact `/128` host keys.
        assert_eq!(
            RemoteIpIssuer.issue(&mut req_a, &depot).await,
            Some("2001:db8:1111:2222::".parse::<IpAddr>().unwrap())
        );
        assert_eq!(
            RemoteIpIssuer.issue(&mut req_a, &depot).await,
            RemoteIpIssuer.issue(&mut req_b, &depot).await
        );
        assert_ne!(
            RemoteIpIssuer::per_host().issue(&mut req_a, &depot).await,
            RemoteIpIssuer::per_host().issue(&mut req_b, &depot).await
        );

        // TrustedProxyIssuer defaults to `/64` IPv6 subnet grouping, while `.per_host()` opts
        // into exact `/128` host keys.
        let proxy_issuer = TrustedProxyIssuer::new(["10.0.0.5".parse::<IpAddr>().unwrap()]);
        let mut proxied_1 =
            make_req_from_proxy("10.0.0.5", Some("2001:db8:1111:2222::aaaa, 10.0.0.5"), None);
        let mut proxied_2 =
            make_req_from_proxy("10.0.0.5", Some("2001:db8:1111:2222::bbbb, 10.0.0.5"), None);
        assert_eq!(
            proxy_issuer.issue(&mut proxied_1, &depot).await,
            Some("2001:db8:1111:2222::".parse::<IpAddr>().unwrap())
        );
        assert_eq!(
            proxy_issuer.issue(&mut proxied_1, &depot).await,
            proxy_issuer.issue(&mut proxied_2, &depot).await
        );
        assert_ne!(
            proxy_issuer
                .clone()
                .per_host()
                .issue(&mut proxied_1, &depot)
                .await,
            proxy_issuer.per_host().issue(&mut proxied_2, &depot).await
        );
    }
}
