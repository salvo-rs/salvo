#![cfg_attr(test, allow(clippy::unwrap_used))]
//! Provide HTTP proxy capabilities for the Salvo web framework.
//!
//! This crate allows you to easily forward requests to upstream servers,
//! supporting both HTTP and HTTPS protocols. It's useful for creating API gateways,
//! load balancers, and reverse proxies.
//!
//! # Example
//!
//! In this example, requests to different hosts are proxied to different upstream servers:
//! - Requests to <http://127.0.0.1:8698/> are proxied to <https://www.rust-lang.org>
//! - Requests to <http://localhost:8698/> are proxied to <https://crates.io>
//!
//! ```no_run
//! # #[cfg(feature = "hyper-client")]
//! # {
//! use salvo_core::prelude::*;
//! use salvo_proxy::Proxy;
//!
//! #[tokio::main]
//! async fn main() {
//!     let router = Router::new()
//!         .push(
//!             Router::new()
//!                 .host("127.0.0.1")
//!                 .path("{**rest}")
//!                 .goal(Proxy::use_hyper_client("https://www.rust-lang.org")),
//!         )
//!         .push(
//!             Router::new()
//!                 .host("localhost")
//!                 .path("{**rest}")
//!                 .goal(Proxy::use_hyper_client("https://crates.io")),
//!         );
//!
//!     let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
//!     Server::new(acceptor).serve(router).await;
//! }
//! # }
//! # #[cfg(not(feature = "hyper-client"))]
//! # fn main() {}
//! ```
#![doc(html_favicon_url = "https://salvo.rs/favicon-32x32.png")]
#![doc(html_logo_url = "https://salvo.rs/images/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::convert::Infallible;
use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyper::upgrade::OnUpgrade;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use salvo_core::http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, HOST, HeaderMap, HeaderName, HeaderValue,
    SET_COOKIE, UPGRADE, VARY,
};
use salvo_core::http::uri::Uri;
use salvo_core::http::{Method, ReqBody, ResBody, StatusCode};
use salvo_core::routing::normalize_url_path;
use salvo_core::{
    BoxedError, Depot, Error, FlowCtrl, Handler, Request, Response, async_trait, cfg_feature,
};

cfg_feature! {
    #![feature = "hyper-client"]
    mod hyper_client;
    pub use hyper_client::*;
}
cfg_feature! {
    #![feature = "reqwest-client"]
    mod reqwest_client;
    pub use reqwest_client::*;
}

cfg_feature! {
    #![feature = "unix-sock-client"]
    #[cfg(any(unix, test))]
    mod unix_sock_client;
    #[cfg(unix)]
    pub use unix_sock_client::*;
}

type HyperRequest = hyper::Request<ReqBody>;
type HyperResponse = hyper::Response<ResBody>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrustedUnixSocketPath(pub(crate) Result<Option<String>, String>);

pub(crate) fn extract_trusted_unix_socket_path(
    upstream_base: &str,
) -> Result<Option<String>, String> {
    let upstream_path = if let Some((_, rest)) = upstream_base.split_once("://") {
        match rest.find('/') {
            Some(idx) => &rest[idx..],
            None => return Ok(None),
        }
    } else if upstream_base.starts_with('/') {
        upstream_base
    } else {
        return Ok(None);
    };

    let Some((sock_end_index, _)) = upstream_path.match_indices(".sock").find(|(index, _)| {
        let remainder = &upstream_path[index + ".sock".len()..];
        remainder.is_empty() || remainder.starts_with('/')
    }) else {
        return Ok(None);
    };

    let sock_path = &upstream_path[..sock_end_index + ".sock".len()];
    if contains_parent_dir_component(sock_path) {
        return Err("Invalid socket path: directory traversal ('..') is not allowed.".into());
    }
    Ok(Some(sock_path.to_owned()))
}

#[cfg(any(test, all(unix, feature = "unix-sock-client")))]
pub(crate) fn extract_unix_paths_from_uri(uri: &Uri) -> Result<(String, String), Error> {
    let full_path = uri.path();
    let Some((sock_end_index, _)) = full_path.match_indices(".sock").find(|(index, _)| {
        let remainder = &full_path[index + ".sock".len()..];
        remainder.is_empty() || remainder.starts_with('/')
    }) else {
        return Err(Error::other(
            "Could not find a .sock file in the URI path to determine the unix socket path.",
        ));
    };
    let sock_path_end = sock_end_index + ".sock".len();
    let sock_path_str = full_path.get(..sock_path_end).ok_or_else(|| {
        Error::other("Invalid URI path: socket path boundary is not valid UTF-8.")
    })?;
    if contains_parent_dir_component(sock_path_str) {
        return Err(Error::other(
            "Invalid socket path: directory traversal ('..') is not allowed.",
        ));
    }
    let mut request_path = full_path
        .get(sock_path_end..)
        .ok_or_else(|| Error::other("Invalid URI path: request path boundary is not valid UTF-8."))?
        .to_owned();
    if request_path.is_empty() {
        request_path = "/".to_owned();
    }
    if let Some(query) = uri.query() {
        request_path.push('?');
        request_path.push_str(query);
    }
    Ok((sock_path_str.to_owned(), request_path))
}

#[cfg(any(test, all(unix, feature = "unix-sock-client")))]
pub(crate) fn resolve_unix_target(
    uri: &Uri,
    trusted: Option<&TrustedUnixSocketPath>,
) -> Result<(String, String), Error> {
    match trusted {
        Some(TrustedUnixSocketPath(Err(message))) => Err(Error::other(message.clone())),
        Some(TrustedUnixSocketPath(Ok(None))) => Err(Error::other(
            "Upstream URI does not specify a trusted .sock path; client request paths cannot select a Unix socket.",
        )),
        Some(TrustedUnixSocketPath(Ok(Some(sock_path)))) => {
            let full_path = uri.path();
            let remainder = full_path.strip_prefix(sock_path.as_str()).ok_or_else(|| {
                Error::other("Proxied URI path does not match the trusted Unix socket prefix.")
            })?;
            if !remainder.is_empty() && !remainder.starts_with('/') {
                return Err(Error::other(
                    "Proxied URI path altered the trusted Unix socket boundary.",
                ));
            }
            let mut request_path = if remainder.is_empty() {
                "/".to_owned()
            } else {
                remainder.to_owned()
            };
            if let Some(query) = uri.query() {
                request_path.push('?');
                request_path.push_str(query);
            }
            Ok((sock_path.clone(), request_path))
        }
        None => extract_unix_paths_from_uri(uri),
    }
}

/// Inspect the final forwarded headers before a shared transport can acquire a connection.
#[cfg(any(
    feature = "hyper-client",
    feature = "reqwest-client",
    all(feature = "unix-sock-client", any(unix, test))
))]
fn reject_connection_bound_auth(headers: &HeaderMap) -> Option<HyperResponse> {
    for value in headers.get_all(AUTHORIZATION) {
        let scheme = value
            .as_bytes()
            .trim_ascii_start()
            .split(|byte| byte.is_ascii_whitespace())
            .next()
            .unwrap_or_default();
        if scheme.eq_ignore_ascii_case(b"NTLM") || scheme.eq_ignore_ascii_case(b"Negotiate") {
            let mut response = HyperResponse::new(ResBody::None);
            *response.status_mut() = StatusCode::BAD_REQUEST;
            return Some(response);
        }
    }
    None
}

const X_FORWARDED_FOR_HEADER_NAME: &str = "x-forwarded-for";
const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

const QUERY_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'`');
const PATH_ENCODE_SET: &AsciiSet = &QUERY_ENCODE_SET
    .add(b'?')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'}');
const SEGMENT_ENCODE_SET: &AsciiSet = &PATH_ENCODE_SET.add(b'%').add(b'/').add(b'\\');

/// Encode URL path. This can be used when building a custom URL path getter.
///
/// Walks the segments separated by `/` and percent-encodes each one in place using
/// [`PATH_ENCODE_SET`], without allocating an intermediate `Vec<String>` or a
/// `String` per segment.
#[inline]
pub(crate) fn encode_url_path(path: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(path.len());
    let mut first = true;
    for segment in path.split('/') {
        if first {
            first = false;
        } else {
            out.push('/');
        }
        // `Display` for `PercentEncode` writes directly into the formatter, so this
        // does not allocate a temporary `String` per segment.
        let _ = write!(
            &mut out,
            "{}",
            utf8_percent_encode(segment, PATH_ENCODE_SET)
        );
    }
    out
}

/// Client trait for implementing different HTTP clients for proxying.
///
/// Implement this trait to create custom proxy clients with different
/// backends or configurations.
/// Clients forwarding connection-bound credentials (NTLM or Negotiate) must isolate the
/// authenticated upstream connection from other downstream clients.
pub trait Client: Send + Sync + 'static {
    /// Error type returned by the client.
    type Error: StdError + Send + Sync + 'static;

    /// Execute a request through the proxy client.
    fn execute(
        &self,
        req: HyperRequest,
        upgraded: Option<OnUpgrade>,
    ) -> impl Future<Output = Result<HyperResponse, Self::Error>> + Send;
}

/// Upstreams trait for selecting target servers.
///
/// Implement this trait to customize how target servers are selected
/// for proxying requests. This can be used to implement load balancing,
/// failover, or other server selection strategies.
pub trait Upstreams: Send + Sync + 'static {
    /// Error type returned when selecting a server fails.
    type Error: StdError + Send + Sync + 'static;

    /// Elect a server to handle the current request.
    fn elect(
        &self,
        req: &Request,
        depot: &Depot,
    ) -> impl Future<Output = Result<&str, Self::Error>> + Send;

    /// Report the outcome of forwarding a request to an elected upstream.
    ///
    /// [`Proxy`] calls this hook after each upstream attempt with `healthy = false`
    /// on client/transport errors, proxy response timeouts, and `502 Bad Gateway`,
    /// `503 Service Unavailable`, or `504 Gateway Timeout` upstream responses,
    /// and `healthy = true` otherwise.
    ///
    /// The default implementation is a no-op.
    fn report_result(&self, _upstream: &str, _healthy: bool) {}
}
impl Upstreams for &'static str {
    type Error = Infallible;

    async fn elect(&self, _: &Request, _: &Depot) -> Result<&str, Self::Error> {
        Ok(*self)
    }
}
impl Upstreams for String {
    type Error = Infallible;
    async fn elect(&self, _: &Request, _: &Depot) -> Result<&str, Self::Error> {
        Ok(self.as_str())
    }
}

impl<const N: usize> Upstreams for [&'static str; N] {
    type Error = Error;
    async fn elect(&self, _: &Request, _: &Depot) -> Result<&str, Self::Error> {
        if self.is_empty() {
            return Err(Error::other("upstreams is empty"));
        }
        let index = fastrand::usize(..self.len());
        Ok(self[index])
    }
}

impl<T> Upstreams for Vec<T>
where
    T: AsRef<str> + Send + Sync + 'static,
{
    type Error = Error;
    async fn elect(&self, _: &Request, _: &Depot) -> Result<&str, Self::Error> {
        if self.is_empty() {
            return Err(Error::other("upstreams is empty"));
        }
        let index = fastrand::usize(..self.len());
        Ok(self[index].as_ref())
    }
}

/// Atomic round-robin [`Upstreams`] selector across a fixed list of upstream URLs.
#[derive(Clone, Debug)]
pub struct RoundRobinUpstreams {
    upstreams: Arc<[String]>,
    cursor: Arc<AtomicUsize>,
}

impl RoundRobinUpstreams {
    /// Create a new round-robin upstream selector from an iterator of upstream URLs.
    #[must_use]
    pub fn new<I, S>(upstreams: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let upstreams: Vec<String> = upstreams.into_iter().map(Into::into).collect();
        Self {
            upstreams: Arc::from(upstreams),
            cursor: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Return the number of configured upstreams.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.upstreams.len()
    }

    /// Return `true` if no upstreams are configured.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.upstreams.is_empty()
    }

    /// Return the configured upstream URLs in rotation order.
    #[inline]
    #[must_use]
    pub fn upstreams(&self) -> &[String] {
        &self.upstreams
    }
}

impl Upstreams for RoundRobinUpstreams {
    type Error = Error;

    async fn elect(&self, _: &Request, _: &Depot) -> Result<&str, Self::Error> {
        if self.upstreams.is_empty() {
            return Err(Error::other("upstreams is empty"));
        }
        let idx = self.cursor.fetch_add(1, Ordering::Relaxed) % self.upstreams.len();
        Ok(self.upstreams[idx].as_str())
    }
}

#[derive(Debug, Default)]
struct UpstreamHealthState {
    consecutive_failures: u32,
    ejected_until: Option<Instant>,
    last_failure_at: Option<Instant>,
}

#[derive(Debug)]
struct HealthTrackedNode {
    url: String,
    state: Mutex<UpstreamHealthState>,
}

const DEFAULT_FAILURE_THRESHOLD: u32 = 3;
const DEFAULT_EJECTION_DURATION: Duration = Duration::from_secs(10);

/// Round-robin [`Upstreams`] selector with passive health tracking and cooldown ejection.
///
/// Nodes that accumulate `failure_threshold` consecutive unhealthy outcomes (transport errors,
/// response timeouts, or `502`/`503`/`504` status codes) are temporarily ejected for
/// `ejection_duration`. If all configured nodes are simultaneously ejected, traffic
/// automatically falls back to the least-recently-failed upstream to avoid a complete blackout.
#[derive(Clone, Debug)]
pub struct HealthAwareUpstreams {
    nodes: Arc<[HealthTrackedNode]>,
    cursor: Arc<AtomicUsize>,
    failure_threshold: u32,
    ejection_duration: Duration,
}

impl HealthAwareUpstreams {
    /// Create a new passive-health-aware upstream selector with a default
    /// `failure_threshold` of `3` and `ejection_duration` of `10s`.
    #[must_use]
    pub fn new<I, S>(upstreams: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let nodes: Vec<HealthTrackedNode> = upstreams
            .into_iter()
            .map(|url| HealthTrackedNode {
                url: url.into(),
                state: Mutex::new(UpstreamHealthState::default()),
            })
            .collect();
        Self {
            nodes: Arc::from(nodes),
            cursor: Arc::new(AtomicUsize::new(0)),
            failure_threshold: DEFAULT_FAILURE_THRESHOLD,
            ejection_duration: DEFAULT_EJECTION_DURATION,
        }
    }

    /// Set the number of consecutive unhealthy outcomes required before ejecting an upstream.
    ///
    /// Values below `1` are clamped to `1`.
    #[inline]
    #[must_use]
    pub fn failure_threshold(mut self, threshold: u32) -> Self {
        self.failure_threshold = threshold.max(1);
        self
    }

    /// Set the cooldown duration for which an ejected upstream is skipped before probing again.
    #[inline]
    #[must_use]
    pub fn ejection_duration(mut self, duration: Duration) -> Self {
        self.ejection_duration = duration;
        self
    }

    /// Return the configured consecutive failure threshold.
    #[inline]
    #[must_use]
    pub fn configured_failure_threshold(&self) -> u32 {
        self.failure_threshold
    }

    /// Return the configured passive ejection cooldown duration.
    #[inline]
    #[must_use]
    pub fn configured_ejection_duration(&self) -> Duration {
        self.ejection_duration
    }

    /// Return the number of configured upstreams.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Return `true` if no upstreams are configured.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Return `true` if the given upstream URL is currently in passive cooldown ejection.
    #[must_use]
    pub fn is_ejected(&self, upstream: &str) -> bool {
        let now = Instant::now();
        self.nodes
            .iter()
            .filter(|node| node.url == upstream)
            .any(|node| {
                let guard = node
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.ejected_until.is_some_and(|until| now < until)
            })
    }
}

impl Upstreams for HealthAwareUpstreams {
    type Error = Error;

    async fn elect(&self, _: &Request, _: &Depot) -> Result<&str, Self::Error> {
        let len = self.nodes.len();
        if len == 0 {
            return Err(Error::other("upstreams is empty"));
        }
        let ticket = self.cursor.fetch_add(1, Ordering::Relaxed);
        let tie_start = ticket % len;
        let now = Instant::now();

        let mut stack_healthy = [0usize; 16];
        let mut overflow_healthy: Vec<usize> = Vec::new();
        let mut healthy_count = 0usize;

        let mut fallback_idx = tie_start;
        let mut oldest_failure: Option<Instant> = None;
        let mut best_tie_rank = len;
        let mut fallback_set = false;

        for (idx, node) in self.nodes.iter().enumerate() {
            let (is_ejected, last_failure_at) = {
                let guard = node
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (
                    guard.ejected_until.is_some_and(|until| now < until),
                    guard.last_failure_at,
                )
            };
            if !is_ejected {
                if let Some(slot) = stack_healthy.get_mut(healthy_count) {
                    *slot = idx;
                } else {
                    overflow_healthy.push(idx);
                }
                healthy_count += 1;
                continue;
            }
            if healthy_count > 0 {
                continue;
            }
            let rotational_rank = (idx + len - tie_start) % len;
            let prefers_candidate = if !fallback_set {
                true
            } else {
                match (last_failure_at, oldest_failure) {
                    (None, Some(_)) => true,
                    (Some(_), None) => false,
                    (None, None) => rotational_rank < best_tie_rank,
                    (Some(candidate_ts), Some(best_ts)) => {
                        candidate_ts < best_ts
                            || (candidate_ts == best_ts && rotational_rank < best_tie_rank)
                    }
                }
            };
            if prefers_candidate {
                fallback_idx = idx;
                oldest_failure = last_failure_at;
                best_tie_rank = rotational_rank;
                fallback_set = true;
            }
        }

        if healthy_count > 0 {
            let slot = ticket % healthy_count;
            let chosen = if slot < stack_healthy.len() {
                stack_healthy[slot]
            } else {
                overflow_healthy[slot - stack_healthy.len()]
            };
            return Ok(self.nodes[chosen].url.as_str());
        }

        Ok(self.nodes[fallback_idx].url.as_str())
    }

    fn report_result(&self, upstream: &str, healthy: bool) {
        let now = Instant::now();
        for node in self.nodes.iter() {
            if node.url != upstream {
                continue;
            }
            let mut guard = node
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if healthy {
                guard.consecutive_failures = 0;
                guard.ejected_until = None;
            } else {
                guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);
                guard.last_failure_at = Some(now);
                if guard.consecutive_failures >= self.failure_threshold
                    && !self.ejection_duration.is_zero()
                {
                    guard.ejected_until = now.checked_add(self.ejection_duration);
                }
            }
        }
    }
}

/// URL part getter. You can use this to get the proxied URL path or query.
pub type UrlPartGetter = Box<dyn Fn(&Request, &Depot) -> Option<String> + Send + Sync + 'static>;

/// Host header getter. You can use this to get the host header for the proxied request.
pub type HostHeaderGetter =
    Box<dyn Fn(&Uri, &Request, &Depot) -> Option<String> + Send + Sync + 'static>;

/// Default URL path getter.
///
/// This getter gets the last param as the rest URL path from the request.
/// In most cases you should use a wildcard param, like `{**rest}`, `{*+rest}`.
///
/// Re-encodes each decoded routing segment independently. An encoded separator
/// remains data in one segment, and a literal percent sign becomes `%25` rather
/// than starting a second decoding pass. The original request URI is unchanged.
pub fn default_url_path_getter(req: &Request, _depot: &Depot) -> Option<String> {
    use std::fmt::Write as _;
    let segments = req.params().tail_segments()?;
    let mut path = String::new();
    for (index, segment) in segments.enumerate() {
        if index > 0 {
            path.push('/');
        }
        let _ = write!(path, "{}", utf8_percent_encode(segment, SEGMENT_ENCODE_SET));
    }
    Some(path)
}

fn normalize_route_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("/{trimmed}")
    }
}

fn strip_route_prefix<'a>(raw_path: &'a str, normalized_prefix: &str) -> Option<&'a str> {
    if normalized_prefix.is_empty() {
        return Some(raw_path);
    }
    if raw_path == normalized_prefix {
        return Some("");
    }
    raw_path
        .strip_prefix(normalized_prefix)
        .filter(|rest| rest.starts_with('/'))
}

/// URL path getter that strips a static route prefix on segment boundaries.
///
/// Returns `None` when the request path equals `prefix` or does not match `prefix` on a
/// `/` segment boundary. Prefer [`Proxy::url_path_prefix`] when non-matching paths should be
/// rejected with `400 Bad Request` rather than forwarded to the upstream root.
pub fn prefix_url_path_getter(prefix: impl AsRef<str>) -> UrlPartGetter {
    let normalized = normalize_route_prefix(prefix.as_ref());
    Box::new(move |req, _depot| {
        let rest = strip_route_prefix(req.uri().path(), &normalized)?;
        (!rest.is_empty()).then(|| rest.to_owned())
    })
}

fn contains_ambiguous_path(path: &str, allow_path_parameters: bool) -> bool {
    let bytes = path.as_bytes();
    let mut segment_start = 0;
    for (index, byte) in path.bytes().enumerate() {
        let decoded = match byte {
            b'/' => {
                segment_start = index + 1;
                continue;
            }
            b';' => b';',
            b'%' if index + 2 < bytes.len() => {
                let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                else {
                    continue;
                };
                high << 4 | low
            }
            _ => continue,
        };
        let ambiguous = match decoded {
            // Servlet upstreams can drop the parameter before resolving dot segments.
            b';' => {
                !allow_path_parameters || matches!(&path[segment_start..index], "" | "." | "..")
            }
            // An escaped percent sign followed by two hex digits can start another escape.
            b'%' => bytes
                .get(index + 3..index + 5)
                .is_some_and(|next| next.iter().all(u8::is_ascii_hexdigit)),
            0 | b'.' | b'/' | b'\\' | b'-' | b'_' | b'~' => true,
            _ => decoded.is_ascii_alphanumeric(),
        };
        if ambiguous {
            return true;
        }
    }
    false
}

fn contains_parent_dir_component(path: &str) -> bool {
    path.split(['/', '\\']).any(|part| part == "..")
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
/// Default URL query getter. This getter returns the query string from the request URI.
pub fn default_url_query_getter(req: &Request, _depot: &Depot) -> Option<String> {
    req.uri().query().map(Into::into)
}

/// Bare hostname getter (omits non-default ports).
///
/// Returns only the host name from the upstream URI without any port suffix. Prefer
/// [`default_host_header_getter`] / [`standard_host_header_getter`] for RFC 9110 compliance.
pub fn bare_host_header_getter(
    forward_uri: &Uri,
    _req: &Request,
    _depot: &Depot,
) -> Option<String> {
    forward_uri.host().map(String::from)
}

/// Default host header getter (RFC 9110 compliant).
///
/// Returns the upstream host and includes the port whenever it differs from the default port
/// for the scheme. To omit non-default ports, configure [`bare_host_header_getter`].
pub fn default_host_header_getter(
    forward_uri: &Uri,
    req: &Request,
    depot: &Depot,
) -> Option<String> {
    standard_host_header_getter(forward_uri, req, depot)
}

/// Standards-compliant host header getter.
///
/// This getter gets the host header from the request URI and adds the port when it is not the
/// default port for the scheme. This follows the Host header behavior specified by modern HTTP
/// semantics (RFC 7230 and RFC 9110).
pub fn standard_host_header_getter(
    forward_uri: &Uri,
    req: &Request,
    depot: &Depot,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::with_capacity(2);

    if let Some(host) = forward_uri.host() {
        parts.push(host.to_owned());

        if let Some(scheme) = forward_uri.scheme_str()
            && let Some(port) = forward_uri.port_u16()
            && ((matches!(scheme, "http" | "ws") && port != 80)
                || (matches!(scheme, "https" | "wss") && port != 443))
        {
            parts.push(port.to_string());
        }
    }

    if parts.is_empty() {
        bare_host_header_getter(forward_uri, req, depot)
    } else {
        Some(parts.join(":"))
    }
}

/// Preserve original host header getter. Propagates the original request `Host` header (or
/// HTTP/2–HTTP/3 `:authority` URI component) to the proxied request, falling back to
/// [`standard_host_header_getter`].
pub fn preserve_original_host_header_getter(
    forward_uri: &Uri,
    req: &Request,
    depot: &Depot,
) -> Option<String> {
    if let Some(host_header) = req.headers().get(HOST)
        && let Ok(host) = host_header.to_str()
    {
        return Some(host.to_owned());
    }
    if let Some(authority) = req.uri().authority() {
        return Some(authority.as_str().to_owned());
    }

    standard_host_header_getter(forward_uri, req, depot)
}

/// Handler that can proxy request to other server.
#[non_exhaustive]
pub struct Proxy<U, C>
where
    U: Upstreams,
    C: Client,
{
    /// Upstreams list.
    pub upstreams: U,
    /// [`Client`] for proxy.
    pub client: C,
    /// URL path getter.
    pub url_path_getter: UrlPartGetter,
    /// URL query getter.
    pub url_query_getter: UrlPartGetter,
    /// Host header getter
    pub host_header_getter: HostHeaderGetter,
    /// Flag to enable x-forwarded-for header.
    pub client_ip_forwarding_enabled: bool,
    /// Flag to reject ambiguous percent-encoded path characters before proxying.
    pub strict_path_normalization_enabled: bool,
    /// Allow parameters on ordinary path segments during strict normalization.
    pub path_parameters_allowed: bool,
    /// Flag to drop the inbound `Authorization` header before forwarding.
    pub strip_authorization_header_enabled: bool,
    url_path_prefix: Option<String>,
    response_timeout: Option<std::time::Duration>,
}

impl<U, C> Debug for Proxy<U, C>
where
    U: Upstreams,
    C: Client,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field(
                "client_ip_forwarding_enabled",
                &self.client_ip_forwarding_enabled,
            )
            .field(
                "strict_path_normalization_enabled",
                &self.strict_path_normalization_enabled,
            )
            .field("response_timeout", &self.response_timeout)
            .field("path_parameters_allowed", &self.path_parameters_allowed)
            .field(
                "strip_authorization_header_enabled",
                &self.strip_authorization_header_enabled,
            )
            .finish_non_exhaustive()
    }
}

impl<U, C> Proxy<U, C>
where
    U: Upstreams,
    U::Error: Into<BoxedError>,
    C: Client,
{
    /// Creates a new `Proxy` with an upstream list.
    ///
    /// The default host header getter is [`standard_host_header_getter`], which forwards the
    /// upstream host and includes a non-default port (RFC 7230 / RFC 9110). To forward only
    /// the bare host name, configure [`bare_host_header_getter`] via
    /// [`Self::host_header_getter`].
    #[must_use]
    pub fn new(upstreams: U, client: C) -> Self {
        Self {
            upstreams,
            client,
            url_path_getter: Box::new(default_url_path_getter),
            url_query_getter: Box::new(default_url_query_getter),
            host_header_getter: Box::new(standard_host_header_getter),
            client_ip_forwarding_enabled: false,
            strict_path_normalization_enabled: true,
            path_parameters_allowed: false,
            strip_authorization_header_enabled: false,
            url_path_prefix: None,
            response_timeout: None,
        }
    }

    /// Creates a new `Proxy` with an upstream list and enables the x-forwarded-for header.
    ///
    /// Client IP forwarding overwrites any inbound `X-Forwarded-For` value with the direct
    /// client IP from the connection.
    pub fn with_client_ip_forwarding(upstreams: U, client: C) -> Self {
        Self {
            upstreams,
            client,
            url_path_getter: Box::new(default_url_path_getter),
            url_query_getter: Box::new(default_url_query_getter),
            host_header_getter: Box::new(standard_host_header_getter),
            client_ip_forwarding_enabled: true,
            strict_path_normalization_enabled: true,
            path_parameters_allowed: false,
            strip_authorization_header_enabled: false,
            url_path_prefix: None,
            response_timeout: None,
        }
    }

    /// Limit the time from starting the upstream request until response headers arrive.
    ///
    /// This includes connecting and sending the request body. Streaming the response
    /// and upgraded connections are unaffected. The Hyper and Reqwest convenience
    /// constructors use 30 seconds. Custom clients keep their own policy by default.
    /// Pass `None` to disable the proxy deadline for long uploads.
    #[must_use]
    pub fn response_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.response_timeout = timeout;
        self
    }

    /// Strips a static route prefix on `/` segment boundaries from the incoming request path
    /// before joining with the upstream URI, without requiring a `{**rest}` wildcard parameter.
    ///
    /// Requests whose path does not match `prefix` on a segment boundary fail closed with
    /// `400 Bad Request` instead of silently forwarding to the upstream root.
    #[inline]
    #[must_use]
    pub fn url_path_prefix(mut self, prefix: impl AsRef<str>) -> Self {
        self.url_path_prefix = Some(normalize_route_prefix(prefix.as_ref()));
        self
    }

    /// Set URL path getter.
    ///
    /// The proxy percent-encodes the returned path but leaves `%` alone, so escapes in it are
    /// forwarded as they are. Return a literal percent sign as `%25`, as
    /// [`default_url_path_getter`] does.
    #[inline]
    #[must_use]
    pub fn url_path_getter<G>(mut self, url_path_getter: G) -> Self
    where
        G: Fn(&Request, &Depot) -> Option<String> + Send + Sync + 'static,
    {
        self.url_path_prefix = None;
        self.url_path_getter = Box::new(url_path_getter);
        self
    }

    /// Set URL query getter.
    #[inline]
    #[must_use]
    pub fn url_query_getter<G>(mut self, url_query_getter: G) -> Self
    where
        G: Fn(&Request, &Depot) -> Option<String> + Send + Sync + 'static,
    {
        self.url_query_getter = Box::new(url_query_getter);
        self
    }

    /// Set host header getter.
    #[inline]
    #[must_use]
    pub fn host_header_getter<G>(mut self, host_header_getter: G) -> Self
    where
        G: Fn(&Uri, &Request, &Depot) -> Option<String> + Send + Sync + 'static,
    {
        self.host_header_getter = Box::new(host_header_getter);
        self
    }

    /// Enable or disable strict path normalization.
    ///
    /// When enabled, the proxy rejects path parameters by default (see
    /// [`Self::allow_path_parameters`]), literal parent-directory (`..`) path components and paths
    /// that still contain percent-encoded `.`, `/`, `\`, or unreserved characters (letters,
    /// digits, `-`, `_`, `~`), or a percent sign followed by two hex digits, after Salvo routing
    /// has extracted the path tail. This is useful when
    /// the proxy is used as a security boundary and the upstream server may perform another decode
    /// or normalization pass.
    #[inline]
    #[must_use]
    pub fn strict_path_normalization(mut self, enable: bool) -> Self {
        self.strict_path_normalization_enabled = enable;
        self
    }

    /// Allow literal or encoded semicolons on ordinary forwarded path segments in strict mode.
    ///
    /// Enable only when the upstream authorizes the resource after interpreting path parameters.
    /// Strict mode still rejects parameters on empty, current-directory and parent-directory
    /// segments and continues checking other ambiguous escapes. The query string is independent.
    #[inline]
    #[must_use]
    pub fn allow_path_parameters(mut self, allow: bool) -> Self {
        self.path_parameters_allowed = allow;
        self
    }

    /// Get upstreams list.
    #[inline]
    pub fn upstreams(&self) -> &U {
        &self.upstreams
    }
    /// Get upstreams mutable list.
    #[inline]
    pub fn upstreams_mut(&mut self) -> &mut U {
        &mut self.upstreams
    }

    /// Get client reference.
    #[inline]
    pub fn client(&self) -> &C {
        &self.client
    }
    /// Get client mutable reference.
    #[inline]
    pub fn client_mut(&mut self) -> &mut C {
        &mut self.client
    }

    /// Enable x-forwarded-for header forwarding.
    ///
    /// In both modes, inbound `Forwarded`, `X-Real-IP` and `X-Forwarded-*`
    /// fields are stripped. Enabling this setting generates `X-Forwarded-For` from the direct
    /// client IP from the connection instead of trusting a client-supplied forwarding chain.
    /// If the peer has no IP address (for example, a Unix socket), the header is omitted.
    #[inline]
    #[must_use]
    pub fn client_ip_forwarding(mut self, enable: bool) -> Self {
        self.client_ip_forwarding_enabled = enable;
        self
    }

    /// Drop the inbound `Authorization` header before forwarding the
    /// request upstream.
    ///
    /// Disabled by default to preserve the typical reverse-proxy
    /// pass-through behaviour. Enable this when the proxy sits in
    /// front of services that should not see the caller's credentials
    /// — for example a public CORS gateway, a third-party API
    /// bridge, or any deployment where the upstream is in a different
    /// trust domain than the inbound client.
    #[inline]
    #[must_use]
    pub fn strip_authorization_header(mut self, enable: bool) -> Self {
        self.strip_authorization_header_enabled = enable;
        self
    }

    #[cfg(test)]
    async fn build_proxied_request(
        &self,
        req: &mut Request,
        depot: &Depot,
    ) -> Result<HyperRequest, Error> {
        self.build_proxied_request_with_upstream(req, depot)
            .await
            .map(|(_, request)| request)
    }

    async fn build_proxied_request_with_upstream(
        &self,
        req: &mut Request,
        depot: &Depot,
    ) -> Result<(String, HyperRequest), Error> {
        let elected_upstream = self
            .upstreams
            .elect(req, depot)
            .await
            .map_err(Error::other)?
            .to_owned();

        if elected_upstream.is_empty() {
            tracing::error!("upstreams is empty");
            return Err(Error::other("upstreams is empty"));
        }
        let upstream = elected_upstream.as_str();

        let path = if let Some(prefix) = &self.url_path_prefix {
            let Some(stripped) = strip_route_prefix(req.uri().path(), prefix) else {
                return Err(Error::other(
                    "request path does not match configured proxy prefix",
                ));
            };
            stripped.to_owned()
        } else {
            (self.url_path_getter)(req, depot).unwrap_or_else(|| {
                // A `None` from the path getter means "no extra path"; the request is
                // forwarded to the upstream root. Log it so a misconfigured custom getter
                // (one that fails to extract the intended segment) is observable instead
                // of silently proxying to the upstream root.
                tracing::debug!("url_path_getter returned None; forwarding to upstream root path");
                String::new()
            })
        };
        if path.contains('\0') {
            return Err(Error::other("NUL in proxy path"));
        }
        if self.strict_path_normalization_enabled {
            if path.contains('\\') || contains_ambiguous_path(&path, self.path_parameters_allowed) {
                return Err(Error::other("ambiguous proxy path"));
            }
            if contains_parent_dir_component(&path) {
                return Err(Error::other("parent directory path segment"));
            }
        }
        let path = encode_url_path(&normalize_url_path(&path));
        let query = (self.url_query_getter)(req, depot);
        // Join paths before appending any configured upstream query.
        let (upstream, fixed_query) = upstream
            .split_once('?')
            .map_or((upstream, None), |(base, query)| (base, Some(query)));
        let trusted_unix_socket = TrustedUnixSocketPath(extract_trusted_unix_socket_path(upstream));
        let path_and_query = if let Some(query) = query {
            if let Some(stripped) = query.strip_prefix('?') {
                format!("{path}?{}", utf8_percent_encode(stripped, QUERY_ENCODE_SET))
            } else {
                format!("{path}?{}", utf8_percent_encode(&query, QUERY_ENCODE_SET))
            }
        } else {
            path
        };
        let forward_url = if upstream.ends_with('/') && path_and_query.starts_with('/') {
            format!("{}{}", upstream.trim_end_matches('/'), path_and_query)
        } else if upstream.ends_with('/') || path_and_query.starts_with('/') {
            format!("{upstream}{path_and_query}")
        } else if path_and_query.is_empty() {
            upstream.to_owned()
        } else if path_and_query.starts_with('?') {
            if upstream
                .split_once("://")
                .is_some_and(|(_, rest)| rest.contains('/'))
            {
                format!("{upstream}{path_and_query}")
            } else {
                format!("{upstream}/{path_and_query}")
            }
        } else {
            format!("{upstream}/{path_and_query}")
        };
        let forward_url = match fixed_query {
            Some(fixed) if !fixed.is_empty() => match forward_url.split_once('?') {
                Some((base, "")) => format!("{base}?{fixed}"),
                Some((base, query)) => format!("{base}?{fixed}&{query}"),
                None => format!("{forward_url}?{fixed}"),
            },
            _ => forward_url,
        };
        let forward_url: Uri = TryFrom::try_from(forward_url).map_err(Error::other)?;
        let mut request_builder = hyper::Request::builder()
            .method(req.method())
            .uri(&forward_url)
            .extension(trusted_unix_socket);
        let had_content_length = req.headers().contains_key(CONTENT_LENGTH);
        let connection_headers = connection_header_names(req.headers());
        let upgrade_type = get_upgrade_type(req.headers());
        for (key, value) in req.headers() {
            if key == HOST
                || key == CONTENT_LENGTH
                || is_hop_by_hop_header(key, &connection_headers)
                || key == "forwarded"
                || key == "x-real-ip"
                || key.as_str().starts_with("x-forwarded-")
            {
                continue;
            }
            if self.strip_authorization_header_enabled && key == AUTHORIZATION {
                continue;
            }
            request_builder = request_builder.header(key, value);
        }
        if let Some(upgrade_type) = upgrade_type {
            if let Some(conn_ctrl) = req.conn_ctrl() {
                request_builder = request_builder.extension(conn_ctrl.clone());
            }
            request_builder =
                request_builder.header(CONNECTION, HeaderValue::from_static("upgrade"));
            match HeaderValue::from_str(&upgrade_type) {
                Ok(upgrade_type) => {
                    request_builder = request_builder.header(UPGRADE, upgrade_type);
                }
                Err(e) => {
                    tracing::error!(error = ?e, "invalid upgrade header value");
                }
            }
        }
        if let Some(host_value) = (self.host_header_getter)(&forward_url, req, depot) {
            match HeaderValue::from_str(&host_value) {
                Ok(host_value) => {
                    request_builder = request_builder.header(HOST, host_value);
                }
                Err(e) => {
                    tracing::error!(error = ?e, "invalid host header value");
                }
            }
        }

        if self.client_ip_forwarding_enabled {
            let xff_header_name = HeaderName::from_static(X_FORWARDED_FOR_HEADER_NAME);
            if let Some(client_ip) = req.remote_addr().ip() {
                match HeaderValue::from_str(&client_ip.to_string()) {
                    Ok(xff) => {
                        if let Some(headers) = request_builder.headers_mut() {
                            headers.insert(&xff_header_name, xff);
                        }
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, "invalid x-forwarded-for header value");
                    }
                }
            }
        }

        let body = req.take_body_for_forwarding()?;
        // Middleware may have consumed or replaced the body. Never reuse the
        // inbound length; let the client frame streams with an unknown length.
        if let Some(length) = hyper::body::Body::size_hint(&body).exact() {
            let method = req.method();
            let anticipates_body = !matches!(
                *method,
                Method::GET
                    | Method::HEAD
                    | Method::DELETE
                    | Method::OPTIONS
                    | Method::TRACE
                    | Method::CONNECT
            );
            let should_send_content_length = if length > 0 {
                true
            } else if *method == Method::TRACE {
                false
            } else {
                anticipates_body || had_content_length
            };
            if should_send_content_length {
                request_builder = request_builder.header(CONTENT_LENGTH, length);
            }
        }
        let request = request_builder.body(body).map_err(Error::other)?;
        Ok((elected_upstream, request))
    }
}

#[async_trait]
impl<U, C> Handler for Proxy<U, C>
where
    U: Upstreams,
    U::Error: Into<BoxedError>,
    C: Client,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        match self.build_proxied_request_with_upstream(req, depot).await {
            Ok((elected_upstream, proxied_request)) => {
                if proxied_request.headers().contains_key(UPGRADE)
                    && req.extensions().get::<OnUpgrade>().is_none()
                {
                    res.status_code(StatusCode::BAD_REQUEST);
                    return;
                }
                let execute = self
                    .client
                    .execute(proxied_request, req.extensions_mut().remove());
                let result = if let Some(timeout) = self.response_timeout {
                    let Ok(result) = tokio::time::timeout(timeout, execute).await else {
                        self.upstreams.report_result(&elected_upstream, false);
                        res.status_code(StatusCode::GATEWAY_TIMEOUT);
                        return;
                    };
                    result
                } else {
                    execute.await
                };
                match result {
                    Ok(response) => {
                        let (
                            salvo_core::http::response::Parts {
                                status,
                                // version,
                                headers,
                                // extensions,
                                ..
                            },
                            body,
                        ) = response.into_parts();
                        let healthy = !matches!(
                            status,
                            StatusCode::BAD_GATEWAY
                                | StatusCode::SERVICE_UNAVAILABLE
                                | StatusCode::GATEWAY_TIMEOUT
                        );
                        self.upstreams.report_result(&elected_upstream, healthy);
                        res.status_code(status);
                        append_end_to_end_headers(res.headers_mut(), &headers, status);
                        res.body(body);
                    }
                    Err(e) => {
                        self.upstreams.report_result(&elected_upstream, false);
                        // A client error can embed the entire upstream URL too.
                        // Keep diagnostics structured without logging URL credentials.
                        tracing::error!(
                            method = %req.method(),
                            path = req.uri().path(),
                            error_type = std::any::type_name_of_val(&e),
                            "upstream request failed"
                        );
                        res.status_code(upstream_error_status(&e));
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    method = %req.method(),
                    path = req.uri().path(),
                    error_type = std::any::type_name_of_val(&e),
                    "build proxied request failed"
                );
                res.status_code(StatusCode::BAD_REQUEST);
            }
        }
    }
}

fn upstream_error_status(err: &(dyn StdError + 'static)) -> StatusCode {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(cause) = current {
        if cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::TimedOut)
            || cause
                .downcast_ref::<tokio::time::error::Elapsed>()
                .is_some()
            || cause
                .downcast_ref::<hyper::Error>()
                .is_some_and(hyper::Error::is_timeout)
        {
            return StatusCode::GATEWAY_TIMEOUT;
        }
        #[cfg(feature = "reqwest-client")]
        if cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
        {
            return StatusCode::GATEWAY_TIMEOUT;
        }
        current = cause.source();
    }
    StatusCode::BAD_GATEWAY
}

#[cfg(any(
    feature = "hyper-client",
    feature = "reqwest-client",
    all(feature = "unix-sock-client", any(unix, test))
))]
fn spawn_upgrade(
    conn_ctrl: Option<salvo_core::conn::ConnCtrl>,
    task: impl Future<Output = ()> + Send + 'static,
) {
    if let Some(conn_ctrl) = conn_ctrl {
        conn_ctrl.relax_timeouts();
        conn_ctrl.spawn_upgrade(task);
    } else {
        tokio::spawn(task);
    }
}

fn connection_header_names(headers: &HeaderMap) -> Vec<HeaderName> {
    headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect()
}

fn is_hop_by_hop_header(name: &HeaderName, connection_headers: &[HeaderName]) -> bool {
    HOP_BY_HOP_HEADERS
        .iter()
        .any(|hop_header| name.as_str().eq_ignore_ascii_case(hop_header))
        || connection_headers.iter().any(|header| header == name)
}

fn append_end_to_end_headers(destination: &mut HeaderMap, source: &HeaderMap, status: StatusCode) {
    // The upstream body replaces any prepared body. Its representation metadata
    // is authoritative, even when an old field is absent from the new response.
    for name in [
        "content-type",
        "content-length",
        "content-encoding",
        "content-range",
        "content-language",
        "content-location",
        "content-disposition",
        "content-md5",
        "content-digest",
        "repr-digest",
        "digest",
        "etag",
        "last-modified",
        "accept-ranges",
    ] {
        destination.remove(name);
    }
    let connection_headers = connection_header_names(source);
    let upgrade_type = if status == StatusCode::SWITCHING_PROTOCOLS {
        get_upgrade_type(source)
    } else {
        None
    };
    for name in source.keys() {
        if is_hop_by_hop_header(name, &connection_headers) {
            continue;
        }
        // Set-Cookie remains additive and Vary preserves outer negotiation.
        // Other upstream fields replace prepared values instead of creating
        // conflicting singleton fields such as Content-Length or Location.
        if name != SET_COOKIE && name != VARY {
            destination.remove(name);
        }
        for value in source.get_all(name) {
            destination.append(name, value.to_owned());
        }
    }
    if let Some(upgrade_type) = upgrade_type {
        destination.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        match HeaderValue::from_str(&upgrade_type) {
            Ok(upgrade_type) => {
                destination.insert(UPGRADE, upgrade_type);
            }
            Err(e) => {
                tracing::error!(error = ?e, "invalid upgrade header value");
            }
        }
    }
}

#[inline]
fn get_upgrade_type(headers: &HeaderMap) -> Option<String> {
    if !connection_header_names(headers).contains(&UPGRADE) {
        return None;
    }
    let values = headers
        .get_all(UPGRADE)
        .iter()
        .map(HeaderValue::to_str)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if values.is_empty() {
        None
    } else {
        Some(values.join(", "))
    }
}

/// Validate the upstream's selected protocols against the client's offers.
///
/// RFC 9110 §7.8 permits multiple offers and a selection of one or more of
/// them. Protocol names compare case-insensitively, while versions are opaque.
#[cfg(any(
    test,
    feature = "hyper-client",
    feature = "reqwest-client",
    all(unix, feature = "unix-sock-client")
))]
#[inline]
pub(crate) fn upgrade_types_match(request: Option<&str>, response: Option<&str>) -> bool {
    let (Some(request), Some(response)) = (request, response) else {
        return false;
    };
    let (Some(offered), Some(selected)) = (upgrade_protocols(request), upgrade_protocols(response))
    else {
        return false;
    };
    !offered.is_empty()
        && !selected.is_empty()
        && selected.iter().all(|(name, version)| {
            offered.iter().any(|(offered_name, offered_version)| {
                name.eq_ignore_ascii_case(offered_name) && version == offered_version
            })
        })
}

#[cfg(any(
    test,
    feature = "hyper-client",
    feature = "reqwest-client",
    all(unix, feature = "unix-sock-client")
))]
fn upgrade_protocols(value: &str) -> Option<Vec<(&str, Option<&str>)>> {
    fn is_token(value: &str) -> bool {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    }
    value
        .split(',')
        .map(|item| item.trim_matches([' ', '\t']))
        .filter(|item| !item.is_empty())
        .map(|item| {
            let (name, version) = item
                .split_once('/')
                .map_or((item, None), |(name, version)| (name, Some(version)));
            (is_token(name) && version.is_none_or(is_token)).then_some((name, version))
        })
        .collect()
}

// Unit tests for Proxy
#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
    use std::str::FromStr;

    #[cfg(feature = "hyper-client")]
    use futures_util::SinkExt;
    use futures_util::StreamExt;
    use salvo_core::conn::SocketAddr;
    #[cfg(feature = "hyper-client")]
    use salvo_core::conn::{Acceptor, Listener};
    #[cfg(feature = "hyper-client")]
    use salvo_core::prelude::{Router, Server, StatusError, TcpListener, handler};
    #[cfg(feature = "hyper-client")]
    use salvo_extra::websocket::WebSocketUpgrade;
    #[cfg(feature = "hyper-client")]
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[cfg(feature = "hyper-client")]
    use tokio_tungstenite::tungstenite::Message;
    #[cfg(feature = "hyper-client")]
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;

    #[cfg(not(feature = "hyper-client"))]
    #[derive(Default, Clone, Debug)]
    struct HyperClient;

    #[cfg(not(feature = "hyper-client"))]
    impl Client for HyperClient {
        type Error = Infallible;

        async fn execute(
            &self,
            _req: HyperRequest,
            _upgraded: Option<OnUpgrade>,
        ) -> Result<HyperResponse, Self::Error> {
            unreachable!("unit tests without hyper-client only inspect request construction")
        }
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn upstream_failure_logs_omit_request_and_error_url_secrets() {
        struct FailedClient;
        impl Client for FailedClient {
            type Error = std::io::Error;
            async fn execute(
                &self,
                req: HyperRequest,
                _: Option<OnUpgrade>,
            ) -> Result<HyperResponse, Self::Error> {
                Err(std::io::Error::other(format!(
                    "failed to connect to {}",
                    req.uri()
                )))
            }
        }

        let mut req = salvo_core::test::TestClient::get(
            "https://local.example/download?token=proxy-secret-marker",
        )
        .build();
        let mut res = Response::new();
        Proxy::new("https://upstream.example", FailedClient)
            .handle(
                &mut req,
                &mut Depot::new(),
                &mut res,
                &mut FlowCtrl::new(vec![]),
            )
            .await;
        assert_eq!(res.status_code, Some(StatusCode::BAD_GATEWAY));
        assert!(!logs_contain("proxy-secret-marker"));
        assert!(logs_contain("upstream request failed"));
        assert!(logs_contain("/download"));
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn upstream_selection_failure_logs_omit_url_secrets() {
        struct FailedUpstreams;
        impl Upstreams for FailedUpstreams {
            type Error = std::io::Error;
            async fn elect(&self, req: &Request, _: &Depot) -> Result<&str, Self::Error> {
                Err(std::io::Error::other(format!(
                    "no upstream for {}",
                    req.uri()
                )))
            }
        }
        struct NeverCalled;
        impl Client for NeverCalled {
            type Error = Infallible;
            async fn execute(
                &self,
                _: HyperRequest,
                _: Option<OnUpgrade>,
            ) -> Result<HyperResponse, Self::Error> {
                unreachable!("failed upstream selection must not execute a request")
            }
        }

        let mut req = salvo_core::test::TestClient::get(
            "https://local.example/selection?token=selection-secret-marker",
        )
        .build();
        let mut res = Response::new();
        Proxy::new(FailedUpstreams, NeverCalled)
            .handle(
                &mut req,
                &mut Depot::new(),
                &mut res,
                &mut FlowCtrl::new(vec![]),
            )
            .await;
        assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(!logs_contain("selection-secret-marker"));
        assert!(logs_contain("build proxied request failed"));
        assert!(logs_contain("/selection"));
    }

    #[cfg(feature = "hyper-client")]
    #[handler]
    async fn websocket_echo(req: &mut Request, res: &mut Response) -> Result<(), StatusError> {
        WebSocketUpgrade::new()
            .upgrade(req, res, |mut ws| async move {
                while let Some(message) = ws.recv().await {
                    let Ok(message) = message else {
                        return;
                    };
                    if ws.send(message).await.is_err() {
                        return;
                    }
                }
            })
            .await
    }

    #[cfg(feature = "hyper-client")]
    async fn spawn_server(router: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let handle = tokio::spawn(async move {
            Server::new(acceptor).serve(router).await;
        });
        (addr, handle)
    }

    #[test]
    fn test_encode_url_path() {
        let path = "/test/path";
        let encoded_path = encode_url_path(path);
        assert_eq!(encoded_path, "/test/path");
    }

    #[test]
    fn test_upgrade_types_match_is_case_insensitive() {
        // RFC 7230 §6.7 — upgrade tokens are case-insensitive.
        assert!(upgrade_types_match(Some("WebSocket"), Some("websocket")));
        assert!(upgrade_types_match(Some("WEBSOCKET"), Some("WebSocket")));
        assert!(upgrade_types_match(Some("h2c"), Some("h2c")));
        assert!(!upgrade_types_match(None, None));

        assert!(!upgrade_types_match(Some("websocket"), Some("h2c")));
        assert!(!upgrade_types_match(Some("websocket"), None));
        assert!(!upgrade_types_match(None, Some("websocket")));
    }

    #[test]
    fn test_upgrade_selection_validates_protocol_lists_and_versions() {
        assert!(upgrade_types_match(
            Some("other, Chat/1, Extra"),
            Some("cHaT/1, extra")
        ));
        assert!(upgrade_types_match(Some(",\tChat/1, "), Some("Chat/1, ")));
        for response in [
            "",
            " ",
            "Other",
            "Chat/2",
            "Chat/1, other",
            "Chat/",
            "Chat/1/2",
            "Chat/ 1",
        ] {
            assert!(
                !upgrade_types_match(Some("Chat/1"), Some(response)),
                "{response}"
            );
        }
        assert!(!upgrade_types_match(
            Some("Chat/Version"),
            Some("Chat/version")
        ));
        assert!(!upgrade_types_match(Some("Chat /1"), Some("Chat/1")));
    }

    #[test]
    fn test_encode_url_path_preserves_segments_and_escapes_unsafe_chars() {
        // Empty input round-trips.
        assert_eq!(encode_url_path(""), "");

        // Leading and trailing slashes survive (they become empty segments).
        assert_eq!(encode_url_path("/"), "/");
        assert_eq!(encode_url_path("//a//b//"), "//a//b//");

        // Unsafe path characters in `PATH_ENCODE_SET` get percent-encoded per
        // segment; the slash separator itself is left intact.
        assert_eq!(encode_url_path("a b/c d"), "a%20b/c%20d");
        assert_eq!(encode_url_path("a/{b}/c"), "a/%7Bb%7D/c");
    }

    #[test]
    fn test_default_url_path_getter_uses_raw_tail() {
        let mut request = Request::new();
        request
            .params_mut()
            .insert("**rest", "guide/../index.html".to_owned());
        let depot = Depot::new();

        assert_eq!(
            default_url_path_getter(&request, &depot).as_deref(),
            Some("guide/../index.html")
        );
    }

    #[test]
    fn test_contains_ambiguous_path_escape() {
        let contains_ambiguous_path_escape = |path: &str| contains_ambiguous_path(path, false);
        assert!(contains_ambiguous_path_escape("%2e%2e/admin"));
        assert!(contains_ambiguous_path_escape("api%2Fadmin"));
        assert!(contains_ambiguous_path_escape("api%5cadmin"));
        assert!(contains_ambiguous_path_escape("%252e%252e/admin"));
        assert!(contains_ambiguous_path_escape("%72eport_note/secret.txt"));
        assert!(contains_ambiguous_path_escape("files/a%41.txt"));
        assert!(contains_ambiguous_path_escape("files/a%7Eb"));
        assert!(contains_ambiguous_path_escape("files/a%2541.txt"));
        assert!(contains_ambiguous_path_escape("files/a%2525"));
        assert!(!contains_ambiguous_path_escape("files/50%off"));
        assert!(!contains_ambiguous_path_escape("files/50%25off"));
        assert!(!contains_ambiguous_path_escape("files/100%25"));
        assert!(!contains_ambiguous_path_escape("files/100%254"));
        assert!(!contains_ambiguous_path_escape("files/a%3Fb%23c"));
        assert!(!contains_ambiguous_path_escape("guide.v1/index.html"));
        assert!(!contains_ambiguous_path_escape("files/%20space"));
    }

    #[test]
    fn test_contains_parent_dir_component() {
        assert!(contains_parent_dir_component("../admin"));
        assert!(contains_parent_dir_component("api/../admin"));
        assert!(contains_parent_dir_component(r"api\..\admin"));
        assert!(!contains_parent_dir_component("guide.v1/index.html"));
        assert!(!contains_parent_dir_component("files/%2e%2e/admin"));
        assert!(!contains_parent_dir_component("..hidden/admin"));
    }

    #[test]
    fn test_get_upgrade_type() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        let upgrade_type = get_upgrade_type(&headers);
        assert_eq!(upgrade_type.as_deref(), Some("websocket"));
    }

    #[test]
    fn test_get_upgrade_type_checks_all_connection_headers() {
        let mut headers = HeaderMap::new();
        headers.append(CONNECTION, HeaderValue::from_static("keep-alive"));
        headers.append(CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));

        let upgrade_type = get_upgrade_type(&headers);

        assert_eq!(upgrade_type.as_deref(), Some("websocket"));
    }

    #[test]
    fn test_connection_header_names() {
        let mut headers = HeaderMap::new();
        headers.append(CONNECTION, HeaderValue::from_static("keep-alive, x-remove"));
        headers.append(CONNECTION, HeaderValue::from_static("x-second"));

        let names = connection_header_names(&headers);
        assert!(names.contains(&HeaderName::from_static("keep-alive")));
        assert!(names.contains(&HeaderName::from_static("x-remove")));
        assert!(names.contains(&HeaderName::from_static("x-second")));
    }

    #[test]
    fn test_host_header_handling() {
        let uri = Uri::from_str("http://host.tld/test").unwrap();
        let mut req = Request::new();
        let depot = Depot::new();

        assert_eq!(
            default_host_header_getter(&uri, &req, &depot),
            Some("host.tld".to_owned())
        );

        let uri_with_port = Uri::from_str("http://host.tld:8080/test").unwrap();
        assert_eq!(
            bare_host_header_getter(&uri_with_port, &req, &depot),
            Some("host.tld".to_owned())
        );
        assert_eq!(
            default_host_header_getter(&uri_with_port, &req, &depot),
            Some("host.tld:8080".to_owned())
        );
        assert_eq!(
            standard_host_header_getter(&uri_with_port, &req, &depot),
            Some("host.tld:8080".to_owned())
        );

        let uri_with_http_port = Uri::from_str("http://host.tld:80/test").unwrap();
        assert_eq!(
            standard_host_header_getter(&uri_with_http_port, &req, &depot),
            Some("host.tld".to_owned())
        );

        let uri_with_https_port = Uri::from_str("https://host.tld:443/test").unwrap();
        assert_eq!(
            standard_host_header_getter(&uri_with_https_port, &req, &depot),
            Some("host.tld".to_owned())
        );

        let uri_with_non_https_scheme_and_https_port =
            Uri::from_str("http://host.tld:443/test").unwrap();
        assert_eq!(
            standard_host_header_getter(&uri_with_non_https_scheme_and_https_port, &req, &depot),
            Some("host.tld:443".to_owned())
        );

        req.headers_mut()
            .insert(HOST, HeaderValue::from_static("test.host.tld"));
        assert_eq!(
            preserve_original_host_header_getter(&uri, &req, &depot),
            Some("test.host.tld".to_owned())
        );
    }

    #[test]
    fn test_proxy_default_host_header_getter_includes_port() {
        // `Proxy::new` now defaults to the standards-compliant getter, which keeps
        // a non-default upstream port in the forwarded `Host`.
        let proxy = Proxy::new(vec!["http://host.tld:8080"], HyperClient::default());
        let uri = Uri::from_str("http://host.tld:8080/test").unwrap();
        let req = Request::new();
        let depot = Depot::new();
        assert_eq!(
            (proxy.host_header_getter)(&uri, &req, &depot),
            Some("host.tld:8080".to_owned())
        );
    }

    #[tokio::test]
    async fn test_build_proxied_request_strips_hop_by_hop_headers() {
        let proxy = Proxy::new(vec!["http://example.com"], HyperClient::default());
        let mut request = Request::new();
        request.replace_body(ReqBody::from(""));
        let depot = Depot::new();

        request
            .headers_mut()
            .insert(HOST, HeaderValue::from_static("client.example"));
        request
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("keep-alive, x-remove"));
        request.headers_mut().insert(
            HeaderName::from_static("keep-alive"),
            HeaderValue::from_static("timeout=5"),
        );
        request.headers_mut().insert(
            HeaderName::from_static("x-remove"),
            HeaderValue::from_static("secret"),
        );
        request.headers_mut().insert(
            HeaderName::from_static("te"),
            HeaderValue::from_static("trailers"),
        );
        request.headers_mut().insert(
            HeaderName::from_static("transfer-encoding"),
            HeaderValue::from_static("chunked"),
        );
        request.headers_mut().insert(
            HeaderName::from_static("x-keep"),
            HeaderValue::from_static("ok"),
        );

        let proxied = proxy
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();

        assert!(proxied.headers().get(CONNECTION).is_none());
        assert!(
            proxied
                .headers()
                .get(HeaderName::from_static("keep-alive"))
                .is_none()
        );
        assert!(
            proxied
                .headers()
                .get(HeaderName::from_static("x-remove"))
                .is_none()
        );
        assert!(
            proxied
                .headers()
                .get(HeaderName::from_static("te"))
                .is_none()
        );
        assert!(
            proxied
                .headers()
                .get(HeaderName::from_static("transfer-encoding"))
                .is_none()
        );
        assert_eq!(
            proxied.headers().get(HeaderName::from_static("x-keep")),
            Some(&HeaderValue::from_static("ok"))
        );
    }

    #[tokio::test]
    async fn upgrade_without_downstream_transport_is_rejected_locally() {
        let proxy = Proxy::new("http://127.0.0.1:0", HyperClient::default());
        let mut request = Request::new();
        request
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("upgrade"));
        request
            .headers_mut()
            .insert(UPGRADE, HeaderValue::from_static("websocket"));
        let mut res = Response::new();
        proxy
            .handle(
                &mut request,
                &mut Depot::new(),
                &mut res,
                &mut FlowCtrl::new(vec![]),
            )
            .await;
        assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
    }

    #[tokio::test]
    async fn test_build_proxied_request_regenerates_upgrade_headers() {
        let proxy = Proxy::new(vec!["http://example.com"], HyperClient::default());
        let mut request = Request::new();
        let depot = Depot::new();

        request
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("x-remove, Upgrade"));
        request
            .headers_mut()
            .insert(UPGRADE, HeaderValue::from_static("websocket"));
        request.headers_mut().insert(
            HeaderName::from_static("x-remove"),
            HeaderValue::from_static("secret"),
        );

        let proxied = proxy
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();

        assert_eq!(
            proxied.headers().get(CONNECTION),
            Some(&HeaderValue::from_static("upgrade"))
        );
        assert_eq!(
            proxied.headers().get(UPGRADE),
            Some(&HeaderValue::from_static("websocket"))
        );
        assert!(
            proxied
                .headers()
                .get(HeaderName::from_static("x-remove"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_build_proxied_request_forwards_authorization_by_default() {
        let proxy = Proxy::new(vec!["http://example.com"], HyperClient::default());
        let mut request = Request::new();
        let depot = Depot::new();

        request
            .headers_mut()
            .insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));

        let proxied = proxy
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();

        assert_eq!(
            proxied.headers().get(AUTHORIZATION),
            Some(&HeaderValue::from_static("Bearer secret"))
        );
    }

    async fn collect_request_body(mut body: ReqBody) -> Vec<u8> {
        let mut bytes = Vec::new();
        while let Some(frame) = body.next().await {
            if let Ok(data) = frame.unwrap().into_data() {
                bytes.extend_from_slice(&data);
            }
        }
        bytes
    }

    #[tokio::test]
    async fn cached_payload_is_forwarded_with_its_actual_length() {
        let proxy = Proxy::new("http://example.com", HyperClient::default());
        for parse_form in [false, true] {
            let mut request = salvo_core::test::TestClient::post("http://localhost/")
                .add_header("content-type", "application/x-www-form-urlencoded", true)
                .add_header("content-length", "999", true)
                .body("field=original")
                .build();
            assert_eq!(request.payload().await.unwrap(), "field=original");
            if parse_form {
                assert_eq!(
                    request
                        .form_data()
                        .await
                        .unwrap()
                        .fields
                        .get("field")
                        .unwrap(),
                    "original"
                );
            }
            let proxied = proxy
                .build_proxied_request(&mut request, &Depot::new())
                .await
                .unwrap();
            assert_eq!(proxied.headers()[CONTENT_LENGTH], "14");
            assert_eq!(
                collect_request_body(proxied.into_body()).await,
                b"field=original"
            );
        }
    }

    #[tokio::test]
    async fn replaced_body_discards_stale_and_duplicate_lengths() {
        let proxy = Proxy::new("http://example.com", HyperClient::default());
        let mut request = salvo_core::test::TestClient::post("http://localhost/")
            .add_header("content-length", "100", true)
            .body("original")
            .build();
        request.payload().await.unwrap();
        request.replace_body(ReqBody::from("new"));
        request
            .headers_mut()
            .append(CONTENT_LENGTH, HeaderValue::from_static("200"));
        let proxied = proxy
            .build_proxied_request(&mut request, &Depot::new())
            .await
            .unwrap();
        assert_eq!(proxied.headers().get_all(CONTENT_LENGTH).iter().count(), 1);
        assert_eq!(proxied.headers()[CONTENT_LENGTH], "3");
        assert_eq!(collect_request_body(proxied.into_body()).await, b"new");
    }

    #[tokio::test]
    async fn consumed_uncached_bodies_are_rejected() {
        let proxy = Proxy::new("http://example.com", HyperClient::default());
        // Form parsing alone retains no raw bytes, including for requests
        // without a length header (such as HTTP/2 or chunked requests).
        let mut form = salvo_core::test::TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body("--b\r\nContent-Disposition: form-data; name=\"field\"\r\n\r\nvalue\r\n--b--\r\n")
            .build();
        form.form_data().await.unwrap();
        form.headers_mut().remove(CONTENT_LENGTH);
        assert!(form.payload().await.is_err());
        assert!(
            proxy
                .build_proxied_request(&mut form, &Depot::new())
                .await
                .is_err()
        );

        for framing in ["content-length", "transfer-encoding"] {
            let mut request = salvo_core::test::TestClient::post("http://localhost/")
                .body("discarded")
                .build();
            request.take_body();
            request.headers_mut().insert(
                HeaderName::from_static(framing),
                HeaderValue::from_static(if framing == "content-length" {
                    "9"
                } else {
                    "chunked"
                }),
            );
            assert!(
                proxy
                    .build_proxied_request(&mut request, &Depot::new())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn unknown_length_body_stays_streamed_without_inbound_framing() {
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::{Context, Poll};

        use hyper::body::{Body, Frame};

        struct UnknownLengthBody(ResBody);
        impl Body for UnknownLengthBody {
            type Data = <ResBody as Body>::Data;
            type Error = BoxedError;

            fn poll_frame(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
                Pin::new(&mut self.0).poll_frame(cx).map_err(Into::into)
            }
        }

        let polled = Arc::new(AtomicBool::new(false));
        let stream_polled = polled.clone();
        let stream = futures_util::stream::once(async move {
            stream_polled.store(true, Ordering::SeqCst);
            Ok::<_, std::io::Error>("streamed")
        });
        let mut request = salvo_core::test::TestClient::post("http://localhost/")
            .add_header("content-length", "999", true)
            .add_header("transfer-encoding", "chunked", true)
            .build();
        request.replace_body(ReqBody::Boxed {
            inner: Box::pin(UnknownLengthBody(ResBody::stream(stream))),
            fuse_config: None,
        });
        let proxy = Proxy::new("http://example.com", HyperClient::default());
        let proxied = proxy
            .build_proxied_request(&mut request, &Depot::new())
            .await
            .unwrap();
        assert!(
            !polled.load(Ordering::SeqCst),
            "request construction must not buffer the stream"
        );
        assert!(!proxied.headers().contains_key(CONTENT_LENGTH));
        assert!(!proxied.headers().contains_key("transfer-encoding"));
        assert_eq!(collect_request_body(proxied.into_body()).await, b"streamed");
    }

    #[tokio::test]
    async fn test_build_proxied_request_strips_authorization_when_enabled() {
        let proxy = Proxy::new(vec!["http://example.com"], HyperClient::default())
            .strip_authorization_header(true);
        let mut request = Request::new();
        let depot = Depot::new();

        request
            .headers_mut()
            .insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
        request.headers_mut().insert(
            HeaderName::from_static("x-keep"),
            HeaderValue::from_static("ok"),
        );

        let proxied = proxy
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();

        assert!(proxied.headers().get(AUTHORIZATION).is_none());
        assert_eq!(
            proxied.headers().get(HeaderName::from_static("x-keep")),
            Some(&HeaderValue::from_static("ok"))
        );
    }

    #[cfg(feature = "hyper-client")]
    #[tokio::test]
    async fn test_proxy_websocket_connection_with_split_connection_headers() {
        let upstream_router = Router::with_path("ws").goal(websocket_echo);
        let (upstream_addr, upstream_server) = spawn_server(upstream_router).await;

        let proxy_router = Router::with_path("{**rest}").goal(Proxy::new(
            vec![format!("http://{upstream_addr}")],
            HyperClient::default(),
        ));
        let (proxy_addr, proxy_server) = spawn_server(proxy_router).await;

        let mut stream = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let request = format!(
            "\
GET /ws HTTP/1.1\r\n\
Host: {proxy_addr}\r\n\
Connection: keep-alive\r\n\
Connection: Upgrade\r\n\
Upgrade: websocket\r\n\
Sec-WebSocket-Version: 13\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();

        let mut response = Vec::new();
        let mut buffer = [0; 1024];
        let header_end = loop {
            let read = stream.read(&mut buffer).await.unwrap();
            assert_ne!(
                read, 0,
                "server closed before websocket handshake completed"
            );
            response.extend_from_slice(&buffer[..read]);
            if let Some(position) = response.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let extra = response.split_off(header_end);
        let response_head = String::from_utf8_lossy(&response);
        assert!(
            response_head.starts_with("HTTP/1.1 101"),
            "unexpected websocket handshake response: {response_head}"
        );
        let response_head_lower = response_head.to_ascii_lowercase();
        assert!(
            response_head_lower.contains("\r\nconnection: upgrade\r\n"),
            "missing connection upgrade header: {response_head}"
        );
        assert!(
            response_head_lower.contains("\r\nupgrade: websocket\r\n"),
            "missing upgrade header: {response_head}"
        );

        let mut websocket = tokio_tungstenite::WebSocketStream::from_partially_read(
            stream,
            extra,
            Role::Client,
            None,
        )
        .await;

        websocket
            .send(Message::text("proxied websocket"))
            .await
            .unwrap();
        let echoed = websocket.next().await.unwrap().unwrap();
        assert_eq!(echoed.into_text().unwrap(), "proxied websocket");

        websocket.close(None).await.unwrap();
        proxy_server.abort();
        upstream_server.abort();
    }

    #[tokio::test]
    async fn test_client_ip_forwarding() {
        let xff_header_name = HeaderName::from_static(X_FORWARDED_FOR_HEADER_NAME);

        let mut request = Request::new();
        let depot = Depot::new();

        let forwarded = [
            "forwarded",
            "x-real-ip",
            "x-forwarded-for",
            "x-forwarded-proto",
            "x-forwarded-host",
            "x-forwarded-port",
        ];
        for name in forwarded {
            request
                .headers_mut()
                .append(name, HeaderValue::from_static("untrusted"));
        }
        let proxy_without_forwarding =
            Proxy::new(vec!["http://example.com"], HyperClient::default());

        assert!(!proxy_without_forwarding.client_ip_forwarding_enabled);
        let outgoing = proxy_without_forwarding
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();
        for name in forwarded {
            assert!(!outgoing.headers().contains_key(name));
        }

        let proxy_with_forwarding = proxy_without_forwarding.client_ip_forwarding(true);

        assert!(proxy_with_forwarding.client_ip_forwarding_enabled);
        let outgoing = proxy_with_forwarding
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();
        for name in forwarded {
            assert!(!outgoing.headers().contains_key(name));
        }

        let proxy =
            Proxy::with_client_ip_forwarding(vec!["http://example.com"], HyperClient::default());
        assert!(proxy.client_ip_forwarding_enabled);

        match proxy.build_proxied_request(&mut request, &depot).await {
            Ok(req) => assert!(req.headers().get(&xff_header_name).is_none()),
            _ => panic!("expected Ok"),
        }

        *request.remote_addr_mut() =
            SocketAddr::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 12345));

        match proxy.build_proxied_request(&mut request, &depot).await {
            Ok(req) => assert_eq!(
                req.headers().get(&xff_header_name),
                Some(&HeaderValue::from_static("127.0.0.1"))
            ),
            _ => panic!("expected Ok"),
        }

        // Test choosing correct IP version depending on remote address.
        *request.remote_addr_mut() =
            SocketAddr::from(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 12345, 0, 0));

        match proxy.build_proxied_request(&mut request, &depot).await {
            Ok(req) => assert_eq!(
                req.headers().get(&xff_header_name),
                Some(&HeaderValue::from_static("::1"))
            ),
            _ => panic!("expected Ok"),
        }

        *request.remote_addr_mut() = SocketAddr::Unknown;

        match proxy.build_proxied_request(&mut request, &depot).await {
            Ok(req) => assert!(req.headers().get(&xff_header_name).is_none()),
            _ => panic!("expected Ok"),
        }

        // Test incoming XFF is overwritten instead of preserving untrusted client input.
        request.headers_mut().insert(
            &xff_header_name,
            HeaderValue::from_static("10.72.0.1, 127.0.0.1"),
        );
        *request.remote_addr_mut() =
            SocketAddr::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 12345));

        match proxy.build_proxied_request(&mut request, &depot).await {
            Ok(req) => assert_eq!(
                req.headers().get(&xff_header_name),
                Some(&HeaderValue::from_static("127.0.0.1"))
            ),
            _ => panic!("expected Ok"),
        }
    }

    #[tokio::test]
    async fn test_build_proxied_request_rejects_parent_dir_tail_by_default() {
        let mut request = Request::new();
        request.params_mut().insert("**rest", "../admin".to_owned());
        let depot = Depot::new();
        let proxy = Proxy::new(vec!["http://example.com/api"], HyperClient::default());

        assert!(
            proxy
                .build_proxied_request(&mut request, &depot)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_build_proxied_request_can_opt_out_of_parent_dir_rejection() {
        let mut request = Request::new();
        request.params_mut().insert("**rest", "../admin".to_owned());
        let depot = Depot::new();
        let proxy = Proxy::new(vec!["http://example.com/api"], HyperClient::default())
            .strict_path_normalization(false);

        let req = proxy
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();
        assert_eq!(req.uri().to_string(), "http://example.com/api/admin");
    }

    #[tokio::test]
    async fn test_build_proxied_request_does_not_turn_backslashes_into_separators() {
        let mut request = Request::new();
        request
            .params_mut()
            .insert("**rest", "guide\\index.html".to_owned());
        let depot = Depot::new();
        let proxy = Proxy::new(vec!["http://example.com/api"], HyperClient::default());

        assert!(
            proxy
                .build_proxied_request(&mut request, &depot)
                .await
                .is_err()
        );
        let proxy = proxy.strict_path_normalization(false);
        let proxied_request = proxy
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();
        assert_eq!(
            proxied_request.uri().to_string(),
            "http://example.com/api/guide%5Cindex.html"
        );
    }

    #[tokio::test]
    async fn test_build_proxied_request_rejects_ambiguous_encoded_tail_by_default() {
        let mut request = Request::new();
        request
            .params_mut()
            .insert("**rest", "%2e%2e/secrets/.env".to_owned());
        let depot = Depot::new();
        let proxy = Proxy::new(vec!["http://example.com/api"], HyperClient::default());

        assert!(
            proxy
                .build_proxied_request(&mut request, &depot)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_build_proxied_request_can_opt_out_of_strict_path_normalization() {
        let mut request = Request::new();
        request
            .params_mut()
            .insert("**rest", "%2e%2e/secrets/.env".to_owned());
        let depot = Depot::new();
        let proxy = Proxy::new(vec!["http://example.com/api"], HyperClient::default())
            .strict_path_normalization(false);

        let proxied_request = proxy
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();
        // The routed tail holds these characters literally, so the upstream
        // must receive them as escaped percent signs to see the same path.
        assert_eq!(
            proxied_request.uri().to_string(),
            "http://example.com/api/%252e%252e/secrets/.env"
        );
    }

    #[tokio::test]
    async fn test_build_proxied_request_strict_path_normalization_rejects_ambiguous_escapes() {
        for path in [
            "%2e%2e/secrets/.env",
            "api%2fadmin",
            "api%5cadmin",
            "%252e%252e/secrets/.env",
            "%72eport_note/secret.txt",
        ] {
            let mut request = Request::new();
            request.params_mut().insert("**rest", path.to_owned());
            let depot = Depot::new();
            let proxy = Proxy::new(vec!["http://example.com/api"], HyperClient::default());

            let err = proxy.build_proxied_request(&mut request, &depot).await;
            assert!(err.is_err(), "path should be rejected: {path}");
        }
    }

    #[test]
    fn test_append_end_to_end_headers_strips_response_hop_by_hop_headers() {
        let mut source = HeaderMap::new();
        source.insert(CONNECTION, HeaderValue::from_static("x-remove"));
        source.insert(UPGRADE, HeaderValue::from_static("websocket"));
        source.insert(
            HeaderName::from_static("transfer-encoding"),
            HeaderValue::from_static("chunked"),
        );
        source.insert(
            HeaderName::from_static("x-remove"),
            HeaderValue::from_static("secret"),
        );
        source.insert(
            HeaderName::from_static("x-keep"),
            HeaderValue::from_static("ok"),
        );

        let mut destination = HeaderMap::new();
        append_end_to_end_headers(&mut destination, &source, StatusCode::OK);

        assert!(destination.get(CONNECTION).is_none());
        assert!(destination.get(UPGRADE).is_none());
        assert!(
            destination
                .get(HeaderName::from_static("transfer-encoding"))
                .is_none()
        );
        assert!(
            destination
                .get(HeaderName::from_static("x-remove"))
                .is_none()
        );
        assert_eq!(
            destination.get(HeaderName::from_static("x-keep")),
            Some(&HeaderValue::from_static("ok"))
        );
    }

    #[test]
    fn test_append_end_to_end_headers_preserves_upgrade_handshake_on_101() {
        let mut source = HeaderMap::new();
        source.insert(CONNECTION, HeaderValue::from_static("Upgrade, x-remove"));
        source.insert(UPGRADE, HeaderValue::from_static("websocket"));
        source.insert(
            HeaderName::from_static("transfer-encoding"),
            HeaderValue::from_static("chunked"),
        );
        source.insert(
            HeaderName::from_static("x-remove"),
            HeaderValue::from_static("secret"),
        );
        source.insert(
            HeaderName::from_static("x-keep"),
            HeaderValue::from_static("ok"),
        );

        let mut destination = HeaderMap::new();
        append_end_to_end_headers(&mut destination, &source, StatusCode::SWITCHING_PROTOCOLS);

        assert_eq!(
            destination.get(CONNECTION),
            Some(&HeaderValue::from_static("upgrade"))
        );
        assert_eq!(
            destination.get(UPGRADE),
            Some(&HeaderValue::from_static("websocket"))
        );
        assert!(
            destination
                .get(HeaderName::from_static("transfer-encoding"))
                .is_none()
        );
        assert!(
            destination
                .get(HeaderName::from_static("x-remove"))
                .is_none()
        );
        assert_eq!(
            destination.get(HeaderName::from_static("x-keep")),
            Some(&HeaderValue::from_static("ok"))
        );
    }

    #[tokio::test]
    async fn test_proxy_query_only_path_ws_port_and_timeout_status() {
        let mut req =
            salvo_core::test::TestClient::get("http://local.example/items?x=1&y=2").build();
        let depot = Depot::new();
        let proxy = Proxy::new("http://backend.example/api", HyperClient::default());
        let proxied = proxy.build_proxied_request(&mut req, &depot).await.unwrap();
        assert_eq!(
            proxied.uri().to_string(),
            "http://backend.example/api?x=1&y=2"
        );

        let fixed = Proxy::new(
            "http://backend.example/api?key=a%2Fb",
            HyperClient::default(),
        )
        .url_path_prefix("/items");
        for (suffix, expected) in [
            ("/42", "/api/42?key=a%2Fb"),
            ("/42?x=1", "/api/42?key=a%2Fb&x=1"),
            ("?x=1", "/api?key=a%2Fb&x=1"),
        ] {
            let mut request =
                salvo_core::test::TestClient::get(format!("http://local.example/items{suffix}"))
                    .build();
            let outgoing = fixed
                .build_proxied_request(&mut request, &depot)
                .await
                .unwrap();
            assert_eq!(outgoing.uri().path_and_query().unwrap().as_str(), expected);
        }

        let bare_proxy = Proxy::new("http://backend.example", HyperClient::default());
        let bare_proxied = bare_proxy
            .build_proxied_request(&mut req, &depot)
            .await
            .unwrap();
        assert_eq!(
            bare_proxied.uri().to_string(),
            "http://backend.example/?x=1&y=2"
        );

        let prefixed_proxy =
            Proxy::new("http://backend.example/v1", HyperClient::default()).url_path_prefix("/api");
        let mut exact_req =
            salvo_core::test::TestClient::get("http://local.example/api?x=1").build();
        assert_eq!(
            prefixed_proxy
                .build_proxied_request(&mut exact_req, &depot)
                .await
                .unwrap()
                .uri()
                .to_string(),
            "http://backend.example/v1?x=1"
        );
        let mut nested_req =
            salvo_core::test::TestClient::get("http://local.example/api/users/42?x=1").build();
        assert_eq!(
            prefixed_proxy
                .build_proxied_request(&mut nested_req, &depot)
                .await
                .unwrap()
                .uri()
                .to_string(),
            "http://backend.example/v1/users/42?x=1"
        );
        let mut mismatch_req =
            salvo_core::test::TestClient::get("http://local.example/api2/users").build();
        assert!(
            prefixed_proxy
                .build_proxied_request(&mut mismatch_req, &depot)
                .await
                .is_err()
        );

        let ws_uri: Uri = "ws://backend.example:9001/socket".parse().unwrap();
        assert_eq!(
            standard_host_header_getter(&ws_uri, &req, &depot).as_deref(),
            Some("backend.example:9001")
        );
        let wss_default: Uri = "wss://backend.example:443/socket".parse().unwrap();
        assert_eq!(
            standard_host_header_getter(&wss_default, &req, &depot).as_deref(),
            Some("backend.example")
        );
        assert_eq!(
            default_host_header_getter(&ws_uri, &req, &depot).as_deref(),
            Some("backend.example:9001")
        );
        assert_eq!(
            bare_host_header_getter(&ws_uri, &req, &depot).as_deref(),
            Some("backend.example")
        );
        let h2_req = salvo_core::test::TestClient::get("https://edge.example:8443/v1").build();
        assert_eq!(
            preserve_original_host_header_getter(&ws_uri, &h2_req, &depot).as_deref(),
            Some("edge.example:8443")
        );
        let getter = prefix_url_path_getter("/api");
        assert_eq!(getter(&exact_req, &depot), None);
        assert_eq!(getter(&nested_req, &depot).as_deref(), Some("/users/42"));
        assert_eq!(getter(&mismatch_req, &depot), None);

        struct StalledClient;
        impl Client for StalledClient {
            type Error = std::io::Error;
            async fn execute(
                &self,
                _req: HyperRequest,
                _upgraded: Option<OnUpgrade>,
            ) -> Result<HyperResponse, Self::Error> {
                std::future::pending().await
            }
        }
        let mut stalled = Response::new();
        Proxy::new("http://backend.example", StalledClient)
            .response_timeout(Some(std::time::Duration::ZERO))
            .handle(
                &mut Request::default(),
                &mut Depot::new(),
                &mut stalled,
                &mut FlowCtrl::new(vec![]),
            )
            .await;
        assert_eq!(stalled.status_code, Some(StatusCode::GATEWAY_TIMEOUT));

        struct TimeoutClient;
        impl Client for TimeoutClient {
            type Error = std::io::Error;
            async fn execute(
                &self,
                _req: HyperRequest,
                _upgraded: Option<OnUpgrade>,
            ) -> Result<HyperResponse, Self::Error> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "upstream timed out",
                ))
            }
        }

        let mut timeout_res = Response::new();
        Proxy::new("http://backend.example", TimeoutClient)
            .handle(
                &mut req,
                &mut Depot::new(),
                &mut timeout_res,
                &mut FlowCtrl::new(vec![]),
            )
            .await;
        assert_eq!(timeout_res.status_code, Some(StatusCode::GATEWAY_TIMEOUT));

        // Verify a built-in client (`ReqwestClient`) wrapping its timeout inside
        // `salvo_core::Error::Other` also classifies as 504 Gateway Timeout.
        #[cfg(feature = "reqwest-client")]
        {
            let stalled_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let stalled_addr = stalled_listener.local_addr().unwrap();
            let hold_socket = tokio::spawn(async move {
                let (_socket, _) = stalled_listener.accept().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            });

            let client = crate::ReqwestClient::new(
                reqwest::Client::builder()
                    .timeout(std::time::Duration::from_millis(40))
                    .build()
                    .unwrap(),
            );
            let mut reqwest_req =
                salvo_core::test::TestClient::get("http://local.example/slow").build();
            let mut reqwest_res = Response::new();
            Proxy::new(format!("http://{stalled_addr}"), client)
                .handle(
                    &mut reqwest_req,
                    &mut Depot::new(),
                    &mut reqwest_res,
                    &mut FlowCtrl::new(vec![]),
                )
                .await;
            hold_socket.abort();
            assert_eq!(reqwest_res.status_code, Some(StatusCode::GATEWAY_TIMEOUT));
        }

        // Verify `salvo_core::Error::Other` wrapping an I/O timeout (as in `HyperClient`)
        // traverses `Error::source` to return 504 Gateway Timeout.
        let wrapped_io_timeout = salvo_core::Error::other(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "connect timeout",
        ));
        assert_eq!(
            upstream_error_status(&wrapped_io_timeout),
            StatusCode::GATEWAY_TIMEOUT
        );
    }

    #[tokio::test]
    async fn test_build_proxied_request_content_length_zero_rules() {
        let proxy = Proxy::new("http://example.com", HyperClient::default());
        let depot = Depot::new();

        // Bodyless methods without inbound Content-Length must not get Content-Length: 0.
        for method in [
            Method::GET,
            Method::HEAD,
            Method::DELETE,
            Method::OPTIONS,
            Method::TRACE,
            Method::CONNECT,
        ] {
            let mut request = Request::new();
            *request.method_mut() = method.clone();
            let proxied = proxy
                .build_proxied_request(&mut request, &depot)
                .await
                .unwrap();
            assert!(
                !proxied.headers().contains_key(CONTENT_LENGTH),
                "{method} without inbound Content-Length should not inject Content-Length: 0"
            );
        }

        // Bodyless methods (except TRACE) preserve Content-Length: 0 when explicitly sent inbound.
        for method in [
            Method::GET,
            Method::HEAD,
            Method::DELETE,
            Method::OPTIONS,
            Method::CONNECT,
        ] {
            let mut request = Request::new();
            *request.method_mut() = method.clone();
            request
                .headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
            let proxied = proxy
                .build_proxied_request(&mut request, &depot)
                .await
                .unwrap();
            assert_eq!(
                proxied.headers().get(CONTENT_LENGTH),
                Some(&HeaderValue::from_static("0")),
                "{method} with inbound Content-Length: 0 should preserve it"
            );
        }

        // TRACE must never emit Content-Length: 0 even if inbound carried Content-Length.
        let mut trace_req = Request::new();
        *trace_req.method_mut() = Method::TRACE;
        trace_req
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        let proxied_trace = proxy
            .build_proxied_request(&mut trace_req, &depot)
            .await
            .unwrap();
        assert!(!proxied_trace.headers().contains_key(CONTENT_LENGTH));

        // Methods that anticipate a body (POST, PUT, PATCH) still emit Content-Length: 0.
        for method in [Method::POST, Method::PUT, Method::PATCH] {
            let mut request = Request::new();
            *request.method_mut() = method.clone();
            let proxied = proxy
                .build_proxied_request(&mut request, &depot)
                .await
                .unwrap();
            assert_eq!(
                proxied.headers().get(CONTENT_LENGTH),
                Some(&HeaderValue::from_static("0")),
                "{method} should still include Content-Length: 0"
            );
        }
    }

    #[tokio::test]
    async fn unix_socket_target_requires_sock_boundary_in_trusted_upstream() {
        let depot = Depot::new();

        // Client paths containing `.sock` against non-socket upstreams must NEVER select a socket.
        for non_sock_upstream in [
            "",
            "http://localhost",
            "http://localhost/",
            "http://unix",
            "http://unix/var/run",
        ] {
            let proxy = Proxy::new(non_sock_upstream, HyperClient::default());
            let mut req =
                salvo_core::test::TestClient::get("http://local.example/var/run/docker.sock/x")
                    .build();
            req.params_mut()
                .insert("**rest", "var/run/docker.sock/x".to_owned());
            match proxy.build_proxied_request(&mut req, &depot).await {
                Err(_) => {
                    // Empty upstream fails directly in `build_proxied_request`.
                    assert!(non_sock_upstream.is_empty());
                }
                Ok(proxied) => {
                    let trusted = proxied.extensions().get::<TrustedUnixSocketPath>();
                    assert!(
                        resolve_unix_target(proxied.uri(), trusted).is_err(),
                        "client path must not inject a .sock target for upstream {non_sock_upstream:?}"
                    );
                }
            }
        }

        // Legitimate socket upstreams preserve the trusted `.sock` path even when the client path
        // itself also contains `.sock` segments.
        for (upstream, client_tail, expected_sock, expected_target) in [
            (
                "/path/to/server.sock",
                "api/items",
                "/path/to/server.sock",
                "/api/items?q=1",
            ),
            (
                "http://unix/run/app.sock.d/server.sock",
                "var/run/docker.sock/info",
                "/run/app.sock.d/server.sock",
                "/var/run/docker.sock/info?q=1",
            ),
            (
                "http://unix/run/server.sock/v1",
                "users",
                "/run/server.sock",
                "/v1/users?q=1",
            ),
        ] {
            let proxy = Proxy::new(upstream, HyperClient::default());
            let mut req = salvo_core::test::TestClient::get(format!(
                "http://local.example/{client_tail}?q=1"
            ))
            .build();
            req.params_mut().insert("**rest", client_tail.to_owned());
            let proxied = proxy.build_proxied_request(&mut req, &depot).await.unwrap();
            let trusted = proxied.extensions().get::<TrustedUnixSocketPath>();
            let (sock_path, target_path) = resolve_unix_target(proxied.uri(), trusted).unwrap();
            assert_eq!(sock_path, expected_sock);
            assert_eq!(target_path, expected_target);
        }
    }
}
