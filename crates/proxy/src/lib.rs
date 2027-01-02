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
use std::pin::Pin;
#[cfg(any(feature = "hyper-client", feature = "reqwest-client"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hyper::body::{Body, Bytes, Frame, SizeHint};
use hyper::upgrade::OnUpgrade;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use salvo_core::http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderMap, HeaderName,
    HeaderValue, SET_COOKIE, TE, TRAILER, TRANSFER_ENCODING, UPGRADE, VARY,
};
use salvo_core::http::uri::Uri;
use salvo_core::http::{Method, ReqBody, ResBody, StatusCode, Version};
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

/// Marker extension inserted by HTTP/1.x clients that wrap `hyper::body::Incoming`
/// in [`ResBody::Boxed`] (such as `ReqwestClient` and pooled `UnixSockClient`) when
/// the upstream HTTP/1.x response has a known fixed byte length and therefore
/// cannot emit chunked trailer frames.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct FixedLengthHttp1Response;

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
    "http2-settings",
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

/// Upstream HTTP protocol framing mode used when forwarding requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpstreamProtocol {
    /// Detect the negotiated upstream protocol automatically per hop.
    #[default]
    Auto,
    /// Upstream connections always use HTTP/1.x framing.
    Http1,
    /// Upstream connections always use HTTP/2 framing, allowing HTTP/1.1-only connection
    /// headers to be stripped immediately without probing and undeclared trailers to stream
    /// without HTTP/1.1 `Trailer` header discovery.
    Http2,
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

    /// Return the configured [`UpstreamProtocol`] framing guarantee for this client.
    ///
    /// Defaults to [`UpstreamProtocol::Auto`]. Clients configured for
    /// [`UpstreamProtocol::Http2`] allow [`Proxy`] to stream undeclared HTTP/2 request
    /// trailers directly without running HTTP/1.1 `Trailer` declaration discovery.
    #[inline]
    fn upstream_protocol(&self) -> UpstreamProtocol {
        UpstreamProtocol::Auto
    }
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
    /// Flag to forward sanitized HTTP trailers (`TE: trailers`, `Trailer`, and trailer frames).
    pub forward_trailers_enabled: bool,
    protected_headers: Vec<HeaderName>,
    url_path_prefix: Option<String>,
    response_timeout: Option<std::time::Duration>,
    upgrade_idle_timeout: Option<std::time::Duration>,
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
            .field("upgrade_idle_timeout", &self.upgrade_idle_timeout)
            .field("path_parameters_allowed", &self.path_parameters_allowed)
            .field(
                "strip_authorization_header_enabled",
                &self.strip_authorization_header_enabled,
            )
            .field("forward_trailers_enabled", &self.forward_trailers_enabled)
            .field("protected_headers", &self.protected_headers)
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
            forward_trailers_enabled: false,
            protected_headers: Vec::new(),
            url_path_prefix: None,
            response_timeout: None,
            upgrade_idle_timeout: None,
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
            forward_trailers_enabled: false,
            protected_headers: Vec::new(),
            url_path_prefix: None,
            response_timeout: None,
            upgrade_idle_timeout: None,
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

    /// Configure an optional bidirectional inactivity timeout for upgraded connections
    /// (such as proxied WebSockets).
    ///
    /// When `Some(timeout)` is configured, upgraded tunnels managed by [`HyperClient`],
    /// [`ReqwestClient`], or [`UnixSockClient`] are terminated cleanly if neither side
    /// reads or writes any bytes for `timeout`, reclaiming abandoned post-upgrade sockets
    /// after HTTP connection-level timeouts are relaxed.
    #[inline]
    #[must_use]
    pub fn upgrade_idle_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.upgrade_idle_timeout = timeout;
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

    /// Enable or disable sanitized HTTP trailer forwarding (`TE: trailers`, `Trailer` headers,
    /// and body trailer frames).
    ///
    /// Disabled by default (`false`), in which case `TE` and `Trailer` headers and any inbound
    /// or upstream body trailer frames are stripped. When enabled (`true`), `TE: trailers` is
    /// preserved on requests, `Trailer` header declarations are filtered, and trailer frames on
    /// streaming request and response bodies are sanitized per RFC 9110 §6.5.1 so hop-by-hop,
    /// framing, routing, authentication, content-coding, conditional, and proxy-forwarding
    /// fields cannot be smuggled in trailers.
    #[inline]
    #[must_use]
    pub fn forward_trailers(mut self, enable: bool) -> Self {
        self.forward_trailers_enabled = enable;
        self
    }

    /// Protect additional custom end-to-end headers (such as middleware-injected identity headers
    /// like `x-auth-user` or `x-tenant-id`) from being stripped if a client or upstream server
    /// names them as `Connection` header tokens.
    ///
    /// Standard hop-by-hop headers (`connection`, `keep-alive`, `proxy-authenticate`,
    /// `proxy-authorization`, `te`, `trailer`, `transfer-encoding`, `upgrade`, `http2-settings`)
    /// remain hop-by-hop and cannot be marked as protected.
    #[must_use]
    pub fn protect_headers<I, H>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = H>,
        H: TryInto<HeaderName>,
    {
        for header in headers {
            match header.try_into() {
                Ok(name) => {
                    if !is_standard_hop_by_hop_header(&name)
                        && !self.protected_headers.contains(&name)
                    {
                        self.protected_headers.push(name);
                    }
                }
                Err(_) => {
                    tracing::warn!("ignoring invalid header name in Proxy::protect_headers");
                }
            }
        }
        self
    }

    #[cfg(test)]
    async fn build_proxied_request(
        &self,
        req: &mut Request,
        depot: &Depot,
    ) -> Result<HyperRequest, Error> {
        self.build_proxied_request_with_upstream(req, depot, None)
            .await
            .map(|(_, request)| request)
    }

    async fn build_proxied_request_with_upstream(
        &self,
        req: &mut Request,
        depot: &Depot,
        deadline: Option<tokio::time::Instant>,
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
        let mut trailer_connection_headers = connection_headers.clone();
        if let Some(ingress) = req.extensions().get::<IngressConnectionNominations>() {
            for name in &ingress.0 {
                if !trailer_connection_headers.contains(name) {
                    trailer_connection_headers.push(name.clone());
                }
            }
        }
        let upgrade_type = get_upgrade_type(req.headers());
        // An h2c tunnel would let subsequent HTTP requests bypass proxy middleware.
        if upgrade_type.as_deref().is_some_and(|offers| {
            offers.split(',').any(|offer| {
                let name = offer.split_once('/').map_or(offer, |(name, _)| name);
                name.trim().eq_ignore_ascii_case("h2c")
            })
        }) {
            return Err(Error::other("h2c upgrades are not supported"));
        }
        for (key, value) in req.headers() {
            if key == HOST
                || key == CONTENT_LENGTH
                || is_hop_by_hop_header(key, &connection_headers, &self.protected_headers)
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
        let raw_body = req.take_body_for_forwarding()?;
        let is_hyper_req_body = matches!(raw_body, ReqBody::Hyper { .. });
        // In HTTP/1.x (RFC 9112 §6.2 / §7.1.2), a fixed-length body (as opposed to
        // chunked transfer-coding, whose `Incoming::size_hint().exact()` is `None`)
        // cannot carry trailers. Preserving its exact `SizeHint` avoids stripping
        // `Content-Length` on HTTP/1.1 `GET` requests with bodies.
        let is_fixed_http1_hyper_req = req.version() <= Version::HTTP_11
            && is_hyper_req_body
            && Body::size_hint(&raw_body).exact().is_some();
        let body_can_carry_trailers = !matches!(raw_body, ReqBody::None | ReqBody::Once(_))
            && !raw_body.is_end_stream()
            && !is_fixed_http1_hyper_req;
        let mut declared_request_trailer = None;
        let mut forward_te_trailers = false;
        if self.forward_trailers_enabled {
            if has_te_trailers(req.headers()) {
                request_builder = request_builder.header(TE, HeaderValue::from_static("trailers"));
                forward_te_trailers = true;
            }
            if body_can_carry_trailers {
                declared_request_trailer =
                    sanitize_trailer_header_value(req.headers(), &trailer_connection_headers);
            }
        }
        if let Some(upgrade_type) = upgrade_type {
            if let Some(conn_ctrl) = req.conn_ctrl() {
                request_builder = request_builder.extension(conn_ctrl.clone());
            }
            if let Some(idle_timeout) = self.upgrade_idle_timeout {
                request_builder = request_builder.extension(UpgradeIdleTimeout(idle_timeout));
            }
            let conn_val = if forward_te_trailers {
                HeaderValue::from_static("upgrade, TE")
            } else {
                HeaderValue::from_static("upgrade")
            };
            request_builder = request_builder.header(CONNECTION, conn_val);
            match HeaderValue::from_str(&upgrade_type) {
                Ok(upgrade_type) => {
                    request_builder = request_builder.header(UPGRADE, upgrade_type);
                }
                Err(e) => {
                    tracing::error!(error = ?e, "invalid upgrade header value");
                }
            }
        } else if forward_te_trailers {
            // RFC 9112 §7.4 requires HTTP/1.1 senders of `TE` to also send `"TE"`
            // within `Connection`. HTTP/2+ clients strip `Connection` while keeping
            // `TE: trailers` (RFC 9113 §8.2.2) before transmitting on an h2/h3 hop.
            request_builder = request_builder.header(CONNECTION, HeaderValue::from_static("TE"));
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

        let mut body = wrap_req_body_for_trailers(
            raw_body,
            self.forward_trailers_enabled && body_can_carry_trailers,
            trailer_connection_headers,
        );
        let mut has_forwarded_trailer_header = false;
        let should_discover_req_trailers = self.forward_trailers_enabled
            && body_can_carry_trailers
            && self.client.upstream_protocol() != UpstreamProtocol::Http2
            && !is_event_stream(req.headers())
            && (req.version() >= Version::HTTP_2 || !req.headers().contains_key(TRAILER));
        if should_discover_req_trailers {
            let (spooled, discovered) = discover_undeclared_trailers_for_http1(
                body,
                is_grpc_content_type(req.headers()),
                deadline,
            )
            .await;
            if spooled.is_end_stream() {
                body = ReqBody::None;
            } else {
                if let Some(merged_trailer) =
                    merge_trailer_headers(declared_request_trailer, discovered)
                {
                    request_builder = request_builder.header(TRAILER, merged_trailer);
                    has_forwarded_trailer_header = true;
                }
                body = ReqBody::Boxed {
                    inner: Box::pin(spooled),
                    fuse_config: None,
                };
            }
        } else if let Some(sanitized_trailer) = declared_request_trailer {
            request_builder = request_builder.header(TRAILER, sanitized_trailer);
            has_forwarded_trailer_header = true;
        }
        // Middleware may have consumed or replaced the body. Never reuse the
        // inbound length; let the client frame streams with an unknown length.
        // HTTP/1.1 trailers require chunked transfer-coding rather than a fixed
        // `Content-Length`, so skip synthesizing `Content-Length` when forwarding
        // a `Trailer` declaration header.
        let mut sent_content_length = false;
        if !has_forwarded_trailer_header && let Some(length) = Body::size_hint(&body).exact() {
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
                sent_content_length = true;
            }
        }
        if !sent_content_length
            && !body.is_end_stream()
            && (has_forwarded_trailer_header || Body::size_hint(&body).exact().is_none())
            && matches!(*req.method(), Method::GET | Method::HEAD)
        {
            // Hyper's HTTP/1.1 client encodes `GET`/`HEAD` requests with unknown
            // body length as `Encoder::length(0)` (silently dropping the body and
            // any trailers) unless `Transfer-Encoding: chunked` is explicitly set.
            // HTTP/2+ clients strip `Transfer-Encoding` before sending on h2/h3.
            request_builder =
                request_builder.header(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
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
        let deadline = self
            .response_timeout
            .map(|timeout| tokio::time::Instant::now() + timeout);
        match self
            .build_proxied_request_with_upstream(req, depot, deadline)
            .await
        {
            Ok((elected_upstream, proxied_request)) => {
                if proxied_request.headers().contains_key(UPGRADE)
                    && req.extensions().get::<OnUpgrade>().is_none()
                {
                    res.status_code(StatusCode::BAD_REQUEST);
                    return;
                }
                if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                    self.upstreams.report_result(&elected_upstream, false);
                    res.status_code(StatusCode::GATEWAY_TIMEOUT);
                    return;
                }
                let execute = self
                    .client
                    .execute(proxied_request, req.extensions_mut().remove());
                let result = if let Some(deadline) = deadline {
                    let Ok(result) = strict_timeout_at(deadline, execute).await else {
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
                                version,
                                headers,
                                extensions,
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
                        let is_hyper_res_body = matches!(body, ResBody::Hyper(_));
                        let is_fixed_http1_hyper_res = (version <= Version::HTTP_11
                            && is_hyper_res_body
                            && Body::size_hint(&body).exact().is_some())
                            || extensions.get::<FixedLengthHttp1Response>().is_some();
                        let body_can_carry_trailers =
                            res_body_can_carry_trailers(&body) && !is_fixed_http1_hyper_res;
                        let connection_headers = append_end_to_end_headers_with_trailers(
                            res.headers_mut(),
                            &headers,
                            status,
                            self.forward_trailers_enabled,
                            body_can_carry_trailers,
                            &self.protected_headers,
                        );
                        let mut wrapped_body = wrap_res_body_for_trailers(
                            body,
                            self.forward_trailers_enabled && body_can_carry_trailers,
                            connection_headers,
                        );
                        let can_emit_response_trailers = self.forward_trailers_enabled
                            && body_can_carry_trailers
                            && !status.is_informational()
                            && !matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
                        // Hyper's HTTP/1.1 encoder only serializes chunked trailer fields whose
                        // names are declared in the response `Trailer` header before headers are
                        // flushed. When downgrading an HTTP/2+ upstream (which may omit `Trailer`
                        // or declare only a subset of trailing fields) or any streaming response
                        // without `Trailer` to an HTTP/1.1 downstream, perform time- and
                        // byte-bounded coalescing to discover trailer field names while still
                        // releasing long-lived or interactive streams on sustained stall.
                        if can_emit_response_trailers
                            && req.version() <= Version::HTTP_11
                            && !is_event_stream(&headers)
                            && (version >= Version::HTTP_2 || !headers.contains_key(TRAILER))
                        {
                            let (spooled, discovered) = discover_undeclared_trailers_for_http1(
                                wrapped_body,
                                is_grpc_content_type(&headers),
                                deadline,
                            )
                            .await;
                            if spooled.is_end_stream() {
                                res.headers_mut().remove(TRAILER);
                                wrapped_body = ResBody::None;
                            } else {
                                if let Some(merged_trailer) = merge_trailer_headers(
                                    res.headers().get(TRAILER).cloned(),
                                    discovered,
                                ) {
                                    res.headers_mut().insert(TRAILER, merged_trailer);
                                }
                                wrapped_body = ResBody::Boxed(Box::pin(spooled));
                            }
                        }
                        res.body(wrapped_body);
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

#[derive(Clone, Copy, Debug)]
pub(crate) struct UpgradeIdleTimeout(pub(crate) std::time::Duration);

#[cfg(any(
    feature = "hyper-client",
    feature = "reqwest-client",
    all(feature = "unix-sock-client", any(unix, test))
))]
struct ActivityTrackedIo<'a, IO: ?Sized> {
    inner: &'a mut IO,
    last_activity: &'a Mutex<tokio::time::Instant>,
}

#[cfg(any(
    feature = "hyper-client",
    feature = "reqwest-client",
    all(feature = "unix-sock-client", any(unix, test))
))]
impl<IO: ?Sized> ActivityTrackedIo<'_, IO> {
    #[inline]
    fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();
    }
}

#[cfg(any(
    feature = "hyper-client",
    feature = "reqwest-client",
    all(feature = "unix-sock-client", any(unix, test))
))]
impl<IO: tokio::io::AsyncRead + Unpin + ?Sized> tokio::io::AsyncRead for ActivityTrackedIo<'_, IO> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut *self.inner).poll_read(cx, buf);
        if matches!(poll, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.touch();
        }
        poll
    }
}

#[cfg(any(
    feature = "hyper-client",
    feature = "reqwest-client",
    all(feature = "unix-sock-client", any(unix, test))
))]
impl<IO: tokio::io::AsyncWrite + Unpin + ?Sized> tokio::io::AsyncWrite
    for ActivityTrackedIo<'_, IO>
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut *self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = poll
            && n > 0
        {
            self.touch();
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

#[cfg(any(
    feature = "hyper-client",
    feature = "reqwest-client",
    all(feature = "unix-sock-client", any(unix, test))
))]
pub(crate) async fn copy_upgraded_tunnel<A, B>(
    a: &mut A,
    b: &mut B,
    idle_timeout: Option<std::time::Duration>,
) -> std::io::Result<(u64, u64)>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + ?Sized,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + ?Sized,
{
    let Some(idle_timeout) = idle_timeout else {
        return tokio::io::copy_bidirectional(a, b).await;
    };
    let last_activity = Mutex::new(tokio::time::Instant::now());
    let mut tracked_a = ActivityTrackedIo {
        inner: a,
        last_activity: &last_activity,
    };
    let mut tracked_b = ActivityTrackedIo {
        inner: b,
        last_activity: &last_activity,
    };
    let watchdog = async {
        loop {
            let deadline = *last_activity.lock().unwrap_or_else(|e| e.into_inner()) + idle_timeout;
            tokio::time::sleep_until(deadline).await;
            let now = tokio::time::Instant::now();
            let current_deadline =
                *last_activity.lock().unwrap_or_else(|e| e.into_inner()) + idle_timeout;
            if now >= current_deadline {
                return Err::<(u64, u64), std::io::Error>(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "upgraded proxy tunnel idle timeout elapsed",
                ));
            }
        }
    };
    tokio::select! {
        res = tokio::io::copy_bidirectional(&mut tracked_a, &mut tracked_b) => res,
        err = watchdog => err,
    }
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

#[inline]
fn is_standard_hop_by_hop_header(name: &HeaderName) -> bool {
    HOP_BY_HOP_HEADERS
        .iter()
        .any(|hop_header| name.as_str().eq_ignore_ascii_case(hop_header))
}

/// Returns `true` if `name` is a standard end-to-end, authentication, cookie, security, caching,
/// framing, CORS, or distributed-tracing header that must never be stripped solely because a peer
/// listed it in a `Connection` header option.
#[must_use]
pub fn is_protected_end_to_end_header(name: &HeaderName) -> bool {
    let lower = name.as_str();
    if lower.starts_with("content-")
        || lower.starts_with("access-control-")
        || lower.starts_with("cross-origin-")
        || lower.starts_with("sec-")
    {
        return true;
    }
    matches!(
        lower,
        "authorization"
            | "cookie"
            | "set-cookie"
            | "host"
            | "origin"
            | "referer"
            | "user-agent"
            | "cache-control"
            | "pragma"
            | "expires"
            | "etag"
            | "last-modified"
            | "age"
            | "vary"
            | "range"
            | "if-match"
            | "if-none-match"
            | "if-modified-since"
            | "if-unmodified-since"
            | "if-range"
            | "accept"
            | "accept-encoding"
            | "accept-language"
            | "accept-ranges"
            | "location"
            | "www-authenticate"
            | "retry-after"
            | "strict-transport-security"
            | "x-frame-options"
            | "x-content-type-options"
            | "referrer-policy"
            | "permissions-policy"
            | "x-xss-protection"
            | "x-request-id"
            | "x-correlation-id"
            | "traceparent"
            | "tracestate"
            | "baggage"
    )
}

#[derive(Clone, Debug, Default)]
struct IngressConnectionNominations(Vec<HeaderName>);

/// Sanitize client `Connection` header tokens in place by immediately removing nominated
/// non-protected hop-by-hop headers while preserving protected end-to-end headers (see
/// [`is_protected_end_to_end_header`]) as well as valid `Upgrade` and `TE` declarations.
///
/// Running this before authentication or request-enrichment middleware prevents an attacker from
/// sending `Connection: x-auth-user` to strip identity headers added later by middleware.
///
/// When [`Proxy::forward_trailers`] is enabled, prefer [`sanitize_request_connection_headers`] or
/// [`StripConnectionHeaders`] so the original client `Connection` nominations are retained on the
/// [`Request`] for trailer filtering.
pub fn sanitize_connection_headers(headers: &mut HeaderMap) {
    if !headers.contains_key(CONNECTION) {
        return;
    }
    let connection_headers = connection_header_names(headers);
    let keep_upgrade = connection_headers.contains(&UPGRADE) && headers.contains_key(UPGRADE);
    let keep_te = connection_headers.contains(&TE) && headers.contains_key(TE);

    for name in &connection_headers {
        if *name == CONNECTION
            || (*name == UPGRADE && keep_upgrade)
            || (*name == TE && keep_te)
            || is_protected_end_to_end_header(name)
        {
            continue;
        }
        let _ = headers.remove(name);
    }

    match (keep_upgrade, keep_te) {
        (true, true) => {
            headers.insert(CONNECTION, HeaderValue::from_static("upgrade, TE"));
        }
        (true, false) => {
            headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        }
        (false, true) => {
            headers.insert(CONNECTION, HeaderValue::from_static("TE"));
        }
        (false, false) => {
            let _ = headers.remove(CONNECTION);
        }
    }
}

/// Sanitize client `Connection` header tokens on `req` while recording the original client
/// `Connection` nominations in `req.extensions()` so [`Proxy::forward_trailers`] continues to
/// filter trailers nominated in the original `Connection` header.
pub fn sanitize_request_connection_headers(req: &mut Request) {
    let nominated = connection_header_names(req.headers());
    if !nominated.is_empty() {
        let mut stored = req
            .extensions_mut()
            .remove::<IngressConnectionNominations>()
            .unwrap_or_default();
        for name in nominated {
            if !stored.0.contains(&name) {
                stored.0.push(name);
            }
        }
        req.extensions_mut().insert(stored);
    }
    sanitize_connection_headers(&mut req.headers_mut());
}

/// Pre-authentication middleware that strips client `Connection`-nominated hop-by-hop headers
/// upon request ingress.
///
/// Place `StripConnectionHeaders` as an outer `hoop` **before** authentication or metadata
/// `hoop`s that inject upstream headers (such as `x-auth-user` or `x-tenant-id`) so client
/// `Connection` tokens cannot strip headers written afterwards by trusted middleware.
#[derive(Clone, Copy, Debug, Default)]
pub struct StripConnectionHeaders;

impl StripConnectionHeaders {
    /// Creates a new `StripConnectionHeaders` middleware.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Handler for StripConnectionHeaders {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        _res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        sanitize_request_connection_headers(req);
    }
}

fn is_hop_by_hop_header(
    name: &HeaderName,
    connection_headers: &[HeaderName],
    protected_headers: &[HeaderName],
) -> bool {
    if is_standard_hop_by_hop_header(name) {
        return true;
    }
    if is_protected_end_to_end_header(name)
        || protected_headers.iter().any(|protected| protected == name)
    {
        return false;
    }
    connection_headers.iter().any(|header| header == name)
}

/// Returns `true` if `name` is prohibited from appearing in HTTP trailers per RFC 9110 §6.5.1
/// or could spoof proxy/client-IP metadata when smuggled in a trailer section.
pub(crate) fn is_forbidden_trailer_field(
    name: &HeaderName,
    connection_headers: &[HeaderName],
) -> bool {
    if is_standard_hop_by_hop_header(name) || connection_headers.iter().any(|header| header == name)
    {
        return true;
    }
    let lower = name.as_str();
    if lower.starts_with(':') || lower.starts_with("x-forwarded-") {
        return true;
    }
    matches!(
        lower,
        // Legacy hop-by-hop field
        "proxy-connection"
            // Message framing & routing (RFC 9110 section 6.5.1)
            | "content-length"
            | "host"
            // Cache controls & response control data (RFC 9110 section 6.5.1, RFC 9111 sections 5 & 7.1)
            | "cache-control"
            | "pragma"
            | "expires"
            | "age"
            | "date"
            | "location"
            | "retry-after"
            | "vary"
            | "warning"
            | "clear-site-data"
            // Authentication & cookies (RFC 9110 section 6.5.1, RFC 6265)
            | "authorization"
            | "www-authenticate"
            | "authentication-info"
            | "proxy-authentication-info"
            | "cookie"
            | "set-cookie"
            // Payload processing & representation framing (RFC 9110 section 6.5.1)
            | "content-encoding"
            | "content-type"
            | "content-range"
            | "content-disposition"
            // Request modifiers & preconditions (RFC 9110 sections 6.5.1 & 13)
            | "expect"
            | "max-forwards"
            | "range"
            | "if-match"
            | "if-none-match"
            | "if-modified-since"
            | "if-unmodified-since"
            | "if-range"
            // Proxy / client-IP / origin metadata
            | "forwarded"
            | "x-real-ip"
            | "true-client-ip"
            | "cf-connecting-ip"
            | "alt-svc"
            | "origin"
    )
}

/// Shared trailer field policy applied identically to `Trailer` header declarations
/// and trailing `HeaderMap` frames in both request and response directions.
#[inline]
pub(crate) fn is_permitted_trailer_field(
    name: &HeaderName,
    connection_headers: &[HeaderName],
) -> bool {
    !is_forbidden_trailer_field(name, connection_headers)
}

fn has_te_trailers(headers: &HeaderMap) -> bool {
    headers
        .get_all(TE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| {
            token
                .trim_matches([' ', '\t'])
                .eq_ignore_ascii_case("trailers")
        })
}

fn sanitize_trailer_header_value(
    headers: &HeaderMap,
    connection_headers: &[HeaderName],
) -> Option<HeaderValue> {
    let mut allowed: Vec<HeaderName> = Vec::new();
    for value in headers.get_all(TRAILER) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for token in raw.split(',') {
            let trimmed = token.trim_matches([' ', '\t']);
            if trimmed.is_empty() {
                continue;
            }
            let Ok(name) = HeaderName::from_bytes(trimmed.as_bytes()) else {
                continue;
            };
            if !is_permitted_trailer_field(&name, connection_headers) {
                continue;
            }
            if !allowed.contains(&name) {
                allowed.push(name);
            }
        }
    }
    if allowed.is_empty() {
        return None;
    }
    let joined = allowed
        .iter()
        .map(HeaderName::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    HeaderValue::from_str(&joined).ok()
}

fn sanitize_trailer_map(trailers: &mut HeaderMap, outer_connection_headers: &[HeaderName]) {
    let local_connection_headers = connection_header_names(trailers);
    let forbidden: Vec<HeaderName> = trailers
        .keys()
        .filter(|name| {
            !is_permitted_trailer_field(name, outer_connection_headers)
                || !is_permitted_trailer_field(name, &local_connection_headers)
        })
        .cloned()
        .collect();
    for name in forbidden {
        let _ = trailers.remove(&name);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrailerMode {
    Strip,
    Sanitize,
}

struct SanitizeTrailersBody<B> {
    inner: B,
    mode: TrailerMode,
    connection_headers: Vec<HeaderName>,
}

impl<B> SanitizeTrailersBody<B> {
    #[inline]
    fn new(inner: B, mode: TrailerMode, connection_headers: Vec<HeaderName>) -> Self {
        Self {
            inner,
            mode,
            connection_headers,
        }
    }
}

impl<B> Body for SanitizeTrailersBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<BoxedError>,
{
    type Data = Bytes;
    type Error = BoxedError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        loop {
            match Pin::new(&mut this.inner).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err.into()))),
                Poll::Ready(Some(Ok(frame))) => {
                    if !frame.is_trailers() {
                        return Poll::Ready(Some(Ok(frame)));
                    }
                    match this.mode {
                        TrailerMode::Strip => {}
                        TrailerMode::Sanitize => {
                            let Ok(mut trailers) = frame.into_trailers() else {
                                continue;
                            };
                            sanitize_trailer_map(&mut trailers, &this.connection_headers);
                            if !trailers.is_empty() {
                                return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
                            }
                        }
                    }
                }
            }
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        let hint = self.inner.size_hint();
        if self.mode == TrailerMode::Sanitize && !self.inner.is_end_stream() {
            // HTTP/1.1 trailers require chunked transfer-coding rather than a fixed
            // `Content-Length`. Hyper infers fixed-length HTTP/1.1 framing whenever
            // `body.size_hint().exact()` returns `Some(len)`, which silently drops
            // any trailing `Frame::trailers`. Preserve the lower bound while leaving
            // the upper bound open whenever trailer forwarding is active.
            let mut unsized_upper = SizeHint::new();
            unsized_upper.set_lower(hint.lower());
            unsized_upper
        } else {
            hint
        }
    }
}

fn wrap_req_body_for_trailers(
    body: ReqBody,
    forward_trailers_enabled: bool,
    connection_headers: Vec<HeaderName>,
) -> ReqBody {
    let mode = if forward_trailers_enabled {
        TrailerMode::Sanitize
    } else {
        TrailerMode::Strip
    };
    match body {
        ReqBody::None | ReqBody::Once(_) => body,
        ReqBody::Hyper { inner, fuse_config } => {
            if inner.is_end_stream() {
                ReqBody::Hyper { inner, fuse_config }
            } else {
                ReqBody::Boxed {
                    inner: Box::pin(SanitizeTrailersBody::new(inner, mode, connection_headers)),
                    fuse_config,
                }
            }
        }
        ReqBody::Boxed { inner, fuse_config } => {
            if inner.is_end_stream() {
                ReqBody::Boxed { inner, fuse_config }
            } else {
                ReqBody::Boxed {
                    inner: Box::pin(SanitizeTrailersBody::new(inner, mode, connection_headers)),
                    fuse_config,
                }
            }
        }
        other => {
            if other.is_end_stream() {
                other
            } else {
                ReqBody::Boxed {
                    inner: Box::pin(SanitizeTrailersBody::new(other, mode, connection_headers)),
                    fuse_config: None,
                }
            }
        }
    }
}

fn wrap_res_body_for_trailers(
    body: ResBody,
    forward_trailers_enabled: bool,
    connection_headers: Vec<HeaderName>,
) -> ResBody {
    let mode = if forward_trailers_enabled {
        TrailerMode::Sanitize
    } else {
        TrailerMode::Strip
    };
    match body {
        ResBody::None | ResBody::Once(_) | ResBody::Chunks(_) | ResBody::Error(_) => body,
        ResBody::Hyper(inner) => {
            if inner.is_end_stream() {
                ResBody::Hyper(inner)
            } else {
                ResBody::Boxed(Box::pin(SanitizeTrailersBody::new(
                    inner,
                    mode,
                    connection_headers,
                )))
            }
        }
        ResBody::Boxed(inner) => {
            if inner.is_end_stream() {
                ResBody::Boxed(inner)
            } else {
                ResBody::Boxed(Box::pin(SanitizeTrailersBody::new(
                    inner,
                    mode,
                    connection_headers,
                )))
            }
        }
        other => {
            if other.is_end_stream() {
                other
            } else {
                ResBody::Boxed(Box::pin(SanitizeTrailersBody::new(
                    other,
                    mode,
                    connection_headers,
                )))
            }
        }
    }
}

/// Maximum payload bytes buffered in memory to discover undeclared HTTP/2+ trailer
/// field names when translating onto an HTTP/1.1 hop. Larger streams switch
/// immediately to live chunked forwarding.
const MAX_UNDECLARED_TRAILER_SPOOL_BYTES: usize = 64 * 1024;

/// Maximum number of ready frames inspected during HTTP/1.1 undeclared-trailer
/// discovery before switching immediately to live streaming, preventing always-ready
/// small-frame or empty-frame streams from spinning through unbounded frames.
const MAX_UNDECLARED_TRAILER_SPOOL_FRAMES: usize = 64;

/// Maximum per-frame idle wait before undeclared-trailer discovery stops buffering
/// and releases buffered headers/chunks for live interactive streaming. Must exceed
/// Linux TCP delayed-ACK (`TCP_DELACK_MIN` = 40 ms, up to 200 ms under load) when
/// Nagle holds trailing `DATA`/`HEADERS` frames behind an unacknowledged preface.
const IDLE_TRAILER_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(250);

/// Maximum total wall-clock wait spent in undeclared-trailer discovery so trickle
/// streams switch to live forwarding promptly within a bounded discovery budget.
const MAX_TRAILER_DISCOVERY_WAIT: Duration = Duration::from_millis(350);

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
}

fn is_grpc_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|mime| {
            let trimmed = mime.trim();
            trimmed
                .get(..16)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("application/grpc"))
                && matches!(trimmed.as_bytes().get(16), None | Some(b'+'))
        })
}

fn trailer_header_from_map(trailers: &HeaderMap) -> Option<HeaderValue> {
    let mut names: Vec<&str> = Vec::new();
    for name in trailers.keys() {
        let s = name.as_str();
        if !names.contains(&s) {
            names.push(s);
        }
    }
    if names.is_empty() {
        return None;
    }
    HeaderValue::from_str(&names.join(", ")).ok()
}

fn merge_trailer_headers(
    declared: Option<HeaderValue>,
    discovered: Option<HeaderValue>,
) -> Option<HeaderValue> {
    match (declared, discovered) {
        (None, None) => None,
        (Some(only), None) | (None, Some(only)) => Some(only),
        (Some(dec), Some(disc)) => {
            let mut names: Vec<String> = Vec::new();
            for hv in [&dec, &disc] {
                if let Ok(raw) = hv.to_str() {
                    for token in raw.split(',') {
                        let trimmed = token.trim_matches([' ', '\t']);
                        if !trimmed.is_empty()
                            && !names
                                .iter()
                                .any(|existing| existing.eq_ignore_ascii_case(trimmed))
                        {
                            names.push(trimmed.to_ascii_lowercase());
                        }
                    }
                }
            }
            if names.is_empty() {
                None
            } else {
                HeaderValue::from_str(&names.join(", ")).ok()
            }
        }
    }
}

struct PrefixedSanitizedBody<B> {
    chunks: std::collections::VecDeque<Bytes>,
    buffered_len: u64,
    trailers: Option<HeaderMap>,
    pending_error: Option<BoxedError>,
    rest: Option<B>,
}

impl<B> Body for PrefixedSanitizedBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<BoxedError>,
{
    type Data = Bytes;
    type Error = BoxedError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        if let Some(chunk) = this.chunks.pop_front() {
            this.buffered_len = this.buffered_len.saturating_sub(chunk.len() as u64);
            return Poll::Ready(Some(Ok(Frame::data(chunk))));
        }
        if let Some(rest) = &mut this.rest {
            match Pin::new(rest).poll_frame(cx) {
                Poll::Ready(None) => {
                    this.rest = None;
                }
                Poll::Ready(Some(Err(err))) => {
                    this.rest = None;
                    this.trailers = None;
                    return Poll::Ready(Some(Err(err.into())));
                }
                Poll::Ready(Some(Ok(frame))) => return Poll::Ready(Some(Ok(frame))),
                Poll::Pending => return Poll::Pending,
            }
        }
        if let Some(trailers) = this.trailers.take() {
            return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
        }
        if let Some(err) = this.pending_error.take() {
            return Poll::Ready(Some(Err(err)));
        }
        Poll::Ready(None)
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.chunks.is_empty()
            && self.trailers.is_none()
            && self.pending_error.is_none()
            && self.rest.as_ref().is_none_or(Body::is_end_stream)
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        if self.rest.is_none() && self.trailers.is_none() && self.pending_error.is_none() {
            return SizeHint::with_exact(self.buffered_len);
        }
        let mut hint = SizeHint::new();
        let rest_lower = self.rest.as_ref().map_or(0, |b| b.size_hint().lower());
        hint.set_lower(self.buffered_len.saturating_add(rest_lower));
        hint
    }
}

#[cfg(any(feature = "hyper-client", feature = "reqwest-client"))]
#[inline]
pub(crate) fn has_http1_only_framing(headers: &HeaderMap) -> bool {
    headers.contains_key(CONNECTION) || headers.contains_key(TRANSFER_ENCODING)
}

#[cfg(any(feature = "hyper-client", feature = "reqwest-client"))]
pub(crate) fn strip_http1_framing_for_h2(headers: &mut HeaderMap) {
    // RFC 9113 §8.2.2 forbids `Connection` and `Transfer-Encoding` in HTTP/2 while
    // permitting `te: trailers`. Note that Hyper's h2 client removes every header
    // listed in `Connection` if `Connection` is left intact, which would strip
    // `TE: trailers` unless `Connection` is removed here first.
    let conn_tokens = connection_header_names(headers);
    let _ = headers.remove(CONNECTION);
    for name in conn_tokens {
        if name != TE {
            let _ = headers.remove(&name);
        }
    }
    let _ = headers.remove(TRANSFER_ENCODING);
    if headers.contains_key(TE) {
        if has_te_trailers(headers) {
            headers.insert(TE, HeaderValue::from_static("trailers"));
        } else {
            let _ = headers.remove(TE);
        }
    }
}

#[cfg(any(feature = "hyper-client", feature = "reqwest-client"))]
pub(crate) struct ProbeBody {
    body: Arc<Mutex<Option<ReqBody>>>,
    dispatched: Arc<AtomicBool>,
    end_stream: bool,
    hint: SizeHint,
}

#[cfg(any(feature = "hyper-client", feature = "reqwest-client"))]
impl Body for ProbeBody {
    type Data = Bytes;
    type Error = BoxedError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.dispatched.store(true, Ordering::Release);
        let mut guard = self
            .body
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_mut() {
            Some(body) => Pin::new(body).poll_frame(cx).map_err(Into::into),
            None => Poll::Ready(None),
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        // Pure metadata query: middleware layers such as `tower_http::follow_redirect`
        // inside `reqwest::Client` inspect `is_end_stream` before dialing a socket, so
        // only `poll_frame` marks the payload as dispatched.
        self.body
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map_or(self.end_stream, Body::is_end_stream)
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.body
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map_or(self.hint, Body::size_hint)
    }
}

#[cfg(any(feature = "hyper-client", feature = "reqwest-client"))]
pub(crate) struct ProbeBodySlot {
    body: Arc<Mutex<Option<ReqBody>>>,
    dispatched: Arc<AtomicBool>,
    end_stream: bool,
    hint: SizeHint,
}

#[cfg(any(feature = "hyper-client", feature = "reqwest-client"))]
impl ProbeBodySlot {
    pub(crate) fn new(body: ReqBody) -> Self {
        let end_stream = Body::is_end_stream(&body);
        let hint = Body::size_hint(&body);
        Self {
            body: Arc::new(Mutex::new(Some(body))),
            dispatched: Arc::new(AtomicBool::new(false)),
            end_stream,
            hint,
        }
    }

    #[cfg(feature = "hyper-client")]
    pub(crate) fn make_probe_req_body(&self) -> ReqBody {
        ReqBody::Boxed {
            inner: Box::pin(ProbeBody {
                body: Arc::clone(&self.body),
                dispatched: Arc::clone(&self.dispatched),
                end_stream: self.end_stream,
                hint: self.hint,
            }),
            fuse_config: None,
        }
    }

    #[cfg(feature = "reqwest-client")]
    pub(crate) fn make_probe_reqwest_body(&self) -> reqwest::Body {
        reqwest::Body::wrap(ProbeBody {
            body: Arc::clone(&self.body),
            dispatched: Arc::clone(&self.dispatched),
            end_stream: self.end_stream,
            hint: self.hint,
        })
    }

    pub(crate) fn take_untouched(self) -> Option<ReqBody> {
        if self.dispatched.load(Ordering::Acquire) {
            return None;
        }
        self.body
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

#[cfg(any(feature = "hyper-client", feature = "reqwest-client"))]
pub(crate) fn is_hyper_unsupported_version_error(err: &(dyn StdError + 'static)) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(cause) = current {
        #[cfg(feature = "hyper-client")]
        if let Some(hyper_err) = cause.downcast_ref::<hyper_util::client::legacy::Error>() {
            return !hyper_err.is_connect()
                && hyper_err.source().is_none()
                && hyper_err
                    .connect_info()
                    .is_some_and(|info| !info.is_negotiated_h2())
                && format!("{hyper_err:?}")
                    == "hyper_util::client::legacy::Error(UserUnsupportedVersion)";
        }
        #[cfg(not(feature = "hyper-client"))]
        if cause.downcast_ref::<reqwest::Error>().is_none()
            && cause.source().is_none()
            && format!("{cause:?}") == "hyper_util::client::legacy::Error(UserUnsupportedVersion)"
        {
            return true;
        }
        current = cause.source();
    }
    false
}

async fn strict_timeout_at<F>(deadline: tokio::time::Instant, fut: F) -> Result<F::Output, ()>
where
    F: Future,
{
    let mut fut = std::pin::pin!(fut);
    let mut sleep = std::pin::pin!(tokio::time::sleep_until(deadline));
    std::future::poll_fn(|cx| {
        if tokio::time::Instant::now() >= deadline || sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(()));
        }
        if let Poll::Ready(output) = fut.as_mut().poll(cx) {
            return Poll::Ready(Ok(output));
        }
        if tokio::time::Instant::now() >= deadline || sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(()));
        }
        Poll::Pending
    })
    .await
}

async fn poll_frame_with_deadline<B>(
    body: &mut B,
    deadline: tokio::time::Instant,
) -> Result<Option<Result<Frame<Bytes>, B::Error>>, ()>
where
    B: Body<Data = Bytes> + Unpin,
{
    let mut sleep = std::pin::pin!(tokio::time::sleep_until(deadline));
    std::future::poll_fn(|cx| {
        if tokio::time::Instant::now() >= deadline || sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(()));
        }
        if let Poll::Ready(frame) = Pin::new(&mut *body).poll_frame(cx) {
            return Poll::Ready(Ok(frame));
        }
        if tokio::time::Instant::now() >= deadline || sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(()));
        }
        Poll::Pending
    })
    .await
}

/// Bounded hop-downgrade adapter that inspects up to [`MAX_UNDECLARED_TRAILER_SPOOL_BYTES`],
/// [`MAX_UNDECLARED_TRAILER_SPOOL_FRAMES`], and [`MAX_TRAILER_DISCOVERY_WAIT`] (capped by
/// `outer_deadline`) to synthesize HTTP/1.1 `Trailer` header declarations for short
/// undeclared-trailer messages while switching seamlessly to live streaming once any
/// discovery budget is exhausted.
async fn discover_undeclared_trailers_for_http1<B>(
    mut body: B,
    fallback_grpc_trailers_on_live_handoff: bool,
    outer_deadline: Option<tokio::time::Instant>,
) -> (PrefixedSanitizedBody<B>, Option<HeaderValue>)
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<BoxedError>,
{
    let mut chunks = std::collections::VecDeque::new();
    let mut buffered_bytes: usize = 0;
    let mut polled_frames: usize = 0;
    let mut collected_trailers: Option<HeaderMap> = None;
    let discovery_cap = tokio::time::Instant::now() + MAX_TRAILER_DISCOVERY_WAIT;
    let hard_cap = outer_deadline.map_or(discovery_cap, |d| d.min(discovery_cap));

    let live_handoff_header = |collected: &Option<HeaderMap>| {
        if let Some(map) = collected {
            trailer_header_from_map(map)
        } else if fallback_grpc_trailers_on_live_handoff {
            Some(HeaderValue::from_static(
                "grpc-status, grpc-message, grpc-status-details-bin",
            ))
        } else {
            None
        }
    };

    loop {
        let now = tokio::time::Instant::now();
        if now >= hard_cap {
            let fallback_header = live_handoff_header(&collected_trailers);
            return (
                PrefixedSanitizedBody {
                    chunks,
                    buffered_len: buffered_bytes as u64,
                    trailers: collected_trailers,
                    pending_error: None,
                    rest: Some(body),
                },
                fallback_header,
            );
        }

        let wait_until = hard_cap.min(now + IDLE_TRAILER_DISCOVERY_TIMEOUT);
        let Ok(next_frame) = poll_frame_with_deadline(&mut body, wait_until).await else {
            // Stream stalled past the idle/total discovery budget (e.g. interactive
            // bidirectional stream or long-lived feed): release headers and any
            // buffered prefix immediately so live forwarding makes progress.
            let fallback_header = live_handoff_header(&collected_trailers);
            return (
                PrefixedSanitizedBody {
                    chunks,
                    buffered_len: buffered_bytes as u64,
                    trailers: collected_trailers,
                    pending_error: None,
                    rest: Some(body),
                },
                fallback_header,
            );
        };

        match next_frame {
            Some(Ok(frame)) => {
                polled_frames = polled_frames.saturating_add(1);
                if frame.is_trailers() {
                    if let Ok(map) = frame.into_trailers()
                        && !map.is_empty()
                    {
                        match &mut collected_trailers {
                            Some(existing) => existing.extend(map),
                            None => collected_trailers = Some(map),
                        }
                    }
                } else if let Ok(data) = frame.into_data()
                    && !data.is_empty()
                {
                    buffered_bytes = buffered_bytes.saturating_add(data.len());
                    chunks.push_back(data);
                }

                if buffered_bytes >= MAX_UNDECLARED_TRAILER_SPOOL_BYTES
                    || polled_frames >= MAX_UNDECLARED_TRAILER_SPOOL_FRAMES
                    || tokio::time::Instant::now() >= hard_cap
                {
                    if body.is_end_stream() {
                        let header = collected_trailers
                            .as_ref()
                            .and_then(trailer_header_from_map);
                        return (
                            PrefixedSanitizedBody {
                                chunks,
                                buffered_len: buffered_bytes as u64,
                                trailers: collected_trailers,
                                pending_error: None,
                                rest: None,
                            },
                            header,
                        );
                    }
                    let fallback_header = live_handoff_header(&collected_trailers);
                    return (
                        PrefixedSanitizedBody {
                            chunks,
                            buffered_len: buffered_bytes as u64,
                            trailers: collected_trailers,
                            pending_error: None,
                            rest: Some(body),
                        },
                        fallback_header,
                    );
                }
            }
            Some(Err(err)) => {
                return (
                    PrefixedSanitizedBody {
                        chunks,
                        buffered_len: buffered_bytes as u64,
                        trailers: None,
                        pending_error: Some(err.into()),
                        rest: None,
                    },
                    None,
                );
            }
            None => {
                let header = collected_trailers
                    .as_ref()
                    .and_then(trailer_header_from_map);
                return (
                    PrefixedSanitizedBody {
                        chunks,
                        buffered_len: buffered_bytes as u64,
                        trailers: collected_trailers,
                        pending_error: None,
                        rest: None,
                    },
                    header,
                );
            }
        }
    }
}

#[inline]
fn res_body_can_carry_trailers(body: &ResBody) -> bool {
    !matches!(
        body,
        ResBody::None | ResBody::Once(_) | ResBody::Chunks(_) | ResBody::Error(_)
    ) && !body.is_end_stream()
}

#[cfg(test)]
fn append_end_to_end_headers(destination: &mut HeaderMap, source: &HeaderMap, status: StatusCode) {
    let _ = append_end_to_end_headers_with_trailers(destination, source, status, false, false, &[]);
}

fn append_end_to_end_headers_with_trailers(
    destination: &mut HeaderMap,
    source: &HeaderMap,
    status: StatusCode,
    forward_trailers_enabled: bool,
    body_can_carry_trailers: bool,
    protected_headers: &[HeaderName],
) -> Vec<HeaderName> {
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
        "trailer",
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
        if is_hop_by_hop_header(name, &connection_headers, protected_headers) {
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
    if forward_trailers_enabled
        && body_can_carry_trailers
        && !status.is_informational()
        && !matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
    {
        // An HTTP/2 upstream (or custom client) can legitimately send `Content-Length`
        // alongside trailing HEADERS without declaring a `Trailer` header. Leaving an
        // explicit `Content-Length` on a potentially trailer-bearing streaming response
        // forces fixed-length HTTP/1.1 framing downstream and drops trailer frames even
        // when `SanitizeTrailersBody::size_hint` clears its exact upper bound.
        destination.remove(CONTENT_LENGTH);
        if let Some(sanitized_trailer) = sanitize_trailer_header_value(source, &connection_headers)
        {
            destination.insert(TRAILER, sanitized_trailer);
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
    connection_headers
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
    async fn rejects_h2c_in_any_upgrade_offer() {
        let proxy = Proxy::new(vec!["http://example.com"], HyperClient::default());
        for offers in [
            &["h2c"][..],
            &["WebSocket, H2C, chat"],
            &["websocket", "h2C"],
            &["h2c/1"],
        ] {
            let mut request = Request::new();
            {
                let mut headers = request.headers_mut();
                headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
                for &offer in offers {
                    headers.append(UPGRADE, HeaderValue::from_static(offer));
                }
            }
            let err = proxy
                .build_proxied_request(&mut request, &Depot::new())
                .await
                .expect_err("h2c must be rejected before forwarding");
            assert_eq!(
                err.to_string(),
                "h2c upgrades are not supported",
                "offers: {offers:?}"
            );
        }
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
        request
            .headers_mut()
            .insert("http2-settings", HeaderValue::from_static("ignored"));
        request.headers_mut().insert(
            HeaderName::from_static("x-remove"),
            HeaderValue::from_static("secret"),
        );

        let proxied = proxy
            .build_proxied_request(&mut request, &depot)
            .await
            .unwrap();

        assert!(!proxied.headers().contains_key("http2-settings"));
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

    #[tokio::test]
    async fn connection_header_cannot_strip_protected_end_to_end_request_headers() {
        let proxy = Proxy::new("http://example.com", HyperClient::default());
        let mut request = salvo_core::test::TestClient::post("http://local.example/api")
            .add_header(
                "connection",
                "x-remove, authorization, cookie, origin, x-request-id, content-type, sec-fetch-site, traceparent, proxy-authorization",
                true,
            )
            .add_header("x-remove", "drop-me", true)
            .add_header("authorization", "Bearer user-token", true)
            .add_header("cookie", "sid=abc", true)
            .add_header("origin", "https://app.example", true)
            .add_header("x-request-id", "req-123", true)
            .add_header("content-type", "application/json", true)
            .add_header("sec-fetch-site", "same-origin", true)
            .add_header(
                "traceparent",
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa11223344-01",
                true,
            )
            .add_header("proxy-authorization", "Basic cHJveHk6c2VjcmV0", true)
            .body("{}")
            .build();

        let proxied = proxy
            .build_proxied_request(&mut request, &Depot::new())
            .await
            .unwrap();
        let headers = proxied.headers();

        assert!(!headers.contains_key(CONNECTION));
        assert!(!headers.contains_key("x-remove"));
        assert!(!headers.contains_key("proxy-authorization"));
        assert_eq!(
            headers.get(AUTHORIZATION),
            Some(&HeaderValue::from_static("Bearer user-token"))
        );
        assert_eq!(
            headers.get("cookie"),
            Some(&HeaderValue::from_static("sid=abc"))
        );
        assert_eq!(
            headers.get("origin"),
            Some(&HeaderValue::from_static("https://app.example"))
        );
        assert_eq!(
            headers.get("x-request-id"),
            Some(&HeaderValue::from_static("req-123"))
        );
        assert_eq!(
            headers.get(CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/json"))
        );
        assert_eq!(
            headers.get("sec-fetch-site"),
            Some(&HeaderValue::from_static("same-origin"))
        );
        assert_eq!(
            headers.get("traceparent"),
            Some(&HeaderValue::from_static(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa11223344-01"
            ))
        );
    }

    #[test]
    fn upstream_connection_header_cannot_strip_protected_response_security_headers() {
        let mut upstream_headers = HeaderMap::new();
        upstream_headers.insert(
            CONNECTION,
            HeaderValue::from_static(
                "content-security-policy, set-cookie, x-frame-options, strict-transport-security, access-control-allow-origin, x-hop-only",
            ),
        );
        upstream_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'"),
        );
        upstream_headers.insert(
            SET_COOKIE,
            HeaderValue::from_static("session=xyz; HttpOnly; Secure"),
        );
        upstream_headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
        upstream_headers.insert(
            "strict-transport-security",
            HeaderValue::from_static("max-age=63072000"),
        );
        upstream_headers.insert(
            "access-control-allow-origin",
            HeaderValue::from_static("https://app.example"),
        );
        upstream_headers.insert("x-hop-only", HeaderValue::from_static("remove-me"));

        let mut dest = HeaderMap::new();
        let conn_names = append_end_to_end_headers_with_trailers(
            &mut dest,
            &upstream_headers,
            StatusCode::OK,
            false,
            false,
            &[],
        );

        // `connection_header_names` still records all nominated tokens for trailer checks.
        assert!(conn_names.contains(&HeaderName::from_static("content-security-policy")));
        assert!(is_forbidden_trailer_field(
            &HeaderName::from_static("x-request-id"),
            &[HeaderName::from_static("x-request-id")],
        ));

        assert!(!dest.contains_key(CONNECTION));
        assert!(!dest.contains_key("x-hop-only"));
        assert_eq!(
            dest.get("content-security-policy"),
            Some(&HeaderValue::from_static("default-src 'self'"))
        );
        assert_eq!(
            dest.get(SET_COOKIE),
            Some(&HeaderValue::from_static("session=xyz; HttpOnly; Secure"))
        );
        assert_eq!(
            dest.get("x-frame-options"),
            Some(&HeaderValue::from_static("DENY"))
        );
        assert_eq!(
            dest.get("strict-transport-security"),
            Some(&HeaderValue::from_static("max-age=63072000"))
        );
        assert_eq!(
            dest.get("access-control-allow-origin"),
            Some(&HeaderValue::from_static("https://app.example"))
        );
    }

    #[tokio::test]
    async fn protect_headers_and_strip_connection_headers_preserve_auth_injected_headers() {
        #[derive(Clone)]
        struct CaptureClient {
            captured: Arc<Mutex<Option<HeaderMap>>>,
        }
        impl Client for CaptureClient {
            type Error = Infallible;
            async fn execute(
                &self,
                req: HyperRequest,
                _upgraded: Option<OnUpgrade>,
            ) -> Result<HyperResponse, Self::Error> {
                *self.captured.lock().unwrap() = Some(req.headers().clone());
                let mut res = HyperResponse::new(ResBody::None);
                res.headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("x-upstream-audit"));
                res.headers_mut()
                    .insert("x-upstream-audit", HeaderValue::from_static("kept"));
                Ok(res)
            }
        }

        // Case 1: `Proxy::protect_headers(["x-auth-user", "x-upstream-audit"])`
        let captured = Arc::new(Mutex::new(None));
        let proxy = Proxy::new(
            "http://backend.example",
            CaptureClient {
                captured: Arc::clone(&captured),
            },
        )
        .protect_headers(["x-auth-user", "x-upstream-audit", "keep-alive"]);

        let mut req = salvo_core::test::TestClient::get("http://local.example/private")
            .add_header("connection", "x-auth-user, keep-alive", true)
            .add_header("keep-alive", "timeout=5", true)
            .add_header("x-auth-user", "alice", true)
            .build();
        let mut res = Response::new();
        proxy
            .handle(
                &mut req,
                &mut Depot::new(),
                &mut res,
                &mut FlowCtrl::new(vec![]),
            )
            .await;

        let forwarded = captured.lock().unwrap().take().unwrap();
        assert_eq!(
            forwarded.get("x-auth-user"),
            Some(&HeaderValue::from_static("alice"))
        );
        assert!(!forwarded.contains_key("keep-alive"));
        assert_eq!(
            res.headers().get("x-upstream-audit"),
            Some(&HeaderValue::from_static("kept"))
        );

        // Case 2: `StripConnectionHeaders` placed before an auth hoop in a Router pipeline
        struct InjectAuthHeader;
        #[async_trait]
        impl Handler for InjectAuthHeader {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                _res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                assert!(
                    !req.headers().contains_key("x-auth-user"),
                    "spoofed client x-auth-user nominated in Connection must be stripped before auth hoop"
                );
                assert_eq!(
                    req.headers().get(AUTHORIZATION),
                    Some(&HeaderValue::from_static("Bearer token"))
                );
                req.headers_mut()
                    .insert("x-auth-user", HeaderValue::from_static("verified-alice"));
            }
        }

        let captured_pipeline = Arc::new(Mutex::new(None));
        let router = salvo_core::Router::with_path("{**rest}")
            .hoop(StripConnectionHeaders::new())
            .hoop(InjectAuthHeader)
            .goal(Proxy::new(
                "http://backend.example",
                CaptureClient {
                    captured: Arc::clone(&captured_pipeline),
                },
            ));
        let service = salvo_core::Service::new(router);

        let response = salvo_core::test::TestClient::get("http://local.example/secure")
            .add_header(
                "connection",
                "x-auth-user, authorization, x-remove, TE",
                true,
            )
            .add_header("x-auth-user", "spoofed-admin", true)
            .add_header("x-remove", "gone", true)
            .add_header("authorization", "Bearer token", true)
            .add_header("te", "trailers", true)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        let pipeline_headers = captured_pipeline.lock().unwrap().take().unwrap();
        assert_eq!(
            pipeline_headers.get("x-auth-user"),
            Some(&HeaderValue::from_static("verified-alice"))
        );
        assert_eq!(
            pipeline_headers.get(AUTHORIZATION),
            Some(&HeaderValue::from_static("Bearer token"))
        );
        assert!(!pipeline_headers.contains_key("x-remove"));

        // Also verify `sanitize_connection_headers` preserves `Connection: upgrade` when `Upgrade`
        // is present.
        let mut upgrade_headers = HeaderMap::new();
        upgrade_headers.insert(
            CONNECTION,
            HeaderValue::from_static("keep-alive, Upgrade, x-auth-user"),
        );
        upgrade_headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        upgrade_headers.insert("x-auth-user", HeaderValue::from_static("spoofed"));
        sanitize_connection_headers(&mut upgrade_headers);
        assert_eq!(
            upgrade_headers.get(CONNECTION),
            Some(&HeaderValue::from_static("upgrade"))
        );
        assert_eq!(
            upgrade_headers.get(UPGRADE),
            Some(&HeaderValue::from_static("websocket"))
        );
        assert!(!upgrade_headers.contains_key("x-auth-user"));
    }

    #[tokio::test]
    async fn strip_connection_headers_retains_nominations_for_forwarded_trailer_filtering() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        use hyper::body::{Body, Bytes, Frame};

        struct StreamWithTrailers {
            sent_data: bool,
            trailers: Option<HeaderMap>,
        }
        impl Body for StreamWithTrailers {
            type Data = Bytes;
            type Error = BoxedError;

            fn poll_frame(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
                if !self.sent_data {
                    self.sent_data = true;
                    return Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"payload")))));
                }
                if let Some(trailers) = self.trailers.take() {
                    return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
                }
                Poll::Ready(None)
            }
        }

        #[derive(Clone)]
        struct CaptureTrailersClient {
            captured: Arc<Mutex<Option<(HeaderMap, Vec<u8>, Option<HeaderMap>)>>>,
        }
        impl Client for CaptureTrailersClient {
            type Error = Infallible;
            async fn execute(
                &self,
                req: HyperRequest,
                _upgraded: Option<OnUpgrade>,
            ) -> Result<HyperResponse, Self::Error> {
                let (parts, mut body) = req.into_parts();
                let mut bytes = Vec::new();
                let mut trailers: Option<HeaderMap> = None;
                while let Some(frame) =
                    std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
                {
                    let frame = frame.unwrap();
                    match frame.into_data() {
                        Ok(data) => bytes.extend_from_slice(&data),
                        Err(frame) => {
                            if let Ok(tr) = frame.into_trailers() {
                                trailers.get_or_insert_with(HeaderMap::new).extend(tr);
                            }
                        }
                    }
                }
                *self.captured.lock().unwrap() = Some((parts.headers, bytes, trailers));
                Ok(HyperResponse::new(ResBody::None))
            }
        }

        let captured = Arc::new(Mutex::new(None));
        let router = salvo_core::Router::with_path("{**rest}")
            .hoop(StripConnectionHeaders::new())
            .goal(
                Proxy::new(
                    "http://backend.example",
                    CaptureTrailersClient {
                        captured: Arc::clone(&captured),
                    },
                )
                .forward_trailers(true),
            );
        let service = salvo_core::Service::new(router);

        let mut req = salvo_core::test::TestClient::post("http://local.example/upload")
            .add_header("connection", "x-outer-hop, TE", true)
            .add_header("te", "trailers", true)
            .add_header("trailer", "x-outer-hop, x-checksum", true)
            .build();
        let mut body_trailers = HeaderMap::new();
        body_trailers.insert("x-outer-hop", HeaderValue::from_static("smuggled"));
        body_trailers.insert("x-checksum", HeaderValue::from_static("sha256=ok"));
        req.replace_body(ReqBody::Boxed {
            inner: Box::pin(StreamWithTrailers {
                sent_data: false,
                trailers: Some(body_trailers),
            }),
            fuse_config: None,
        });

        let res = service.handle(req).await;
        assert_eq!(res.status_code, Some(StatusCode::OK));

        let (forwarded_headers, forwarded_body, forwarded_trailers) = captured
            .lock()
            .unwrap()
            .take()
            .expect("captured upstream request");
        assert_eq!(forwarded_body.as_slice(), b"payload");
        assert_eq!(
            forwarded_headers.get(TRAILER),
            Some(&HeaderValue::from_static("x-checksum"))
        );
        let trailers = forwarded_trailers.expect("expected forwarded trailers");
        assert!(!trailers.contains_key("x-outer-hop"));
        assert_eq!(
            trailers.get("x-checksum"),
            Some(&HeaderValue::from_static("sha256=ok"))
        );
    }

    #[cfg(any(
        feature = "hyper-client",
        feature = "reqwest-client",
        all(feature = "unix-sock-client", any(unix, test))
    ))]
    #[tokio::test]
    async fn copy_upgraded_tunnel_enforces_idle_timeout_while_allowing_active_traffic() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Stalled tunnel times out cleanly once `idle_timeout` elapses.
        let (mut a1, _a2) = tokio::io::duplex(64);
        let (mut b1, _b2) = tokio::io::duplex(64);
        let err = super::copy_upgraded_tunnel(
            &mut a1,
            &mut b1,
            Some(std::time::Duration::from_millis(40)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        // 2. Active traffic resets the idle deadline and completes normally on EOF.
        let (mut client_side, mut proxy_a) = tokio::io::duplex(64);
        let (mut proxy_b, mut upstream_side) = tokio::io::duplex(64);
        let driver = tokio::spawn(async move {
            for msg in [b"ping1", b"ping2", b"ping3"] {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                client_side.write_all(msg).await.unwrap();
                let mut buf = [0u8; 5];
                upstream_side.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, msg);
            }
            drop(client_side);
            drop(upstream_side);
        });
        let (a_to_b, b_to_a) = super::copy_upgraded_tunnel(
            &mut proxy_a,
            &mut proxy_b,
            Some(std::time::Duration::from_millis(80)),
        )
        .await
        .unwrap();
        driver.await.unwrap();
        assert_eq!(a_to_b, 15);
        assert_eq!(b_to_a, 0);
    }
}
