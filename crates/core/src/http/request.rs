//! HTTP request.
use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};
#[cfg(any(feature = "quinn", feature = "matched-path"))]
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "response-observers")]
use std::sync::{Mutex, Weak};

use bytes::Bytes;
#[cfg(feature = "cookie")]
use cookie::{Cookie, CookieJar};
use http::Extensions;
use http::header::{ACCEPT, AsHeaderName, CONTENT_TYPE, HeaderMap, HeaderValue, IntoHeaderName};
use http::method::Method;
pub use http::request::Parts;
use http::uri::{Scheme, Uri};
use http_body_util::{BodyExt, Limited};
use multimap::MultiMap;
use serde::de::Deserialize;

use crate::conn::{ConnCtrl, SocketAddr};
use crate::extract::{Extractible, Metadata};
use crate::fuse::TransProto;
use crate::http::body::ReqBody;
#[cfg(feature = "multipart")]
use crate::http::form::FilePart;
use crate::http::form::{FormData, FormLimits};
use crate::http::{Mime, ParseError, ParseResult, Response, Version};
use crate::routing::PathParams;
use crate::serde::{
    from_header_multi_val, from_header_multi_val_with_key, from_request, from_str_map,
    from_str_multi_map, from_str_multi_val_with_key, from_str_val_with_key,
};
use crate::{Depot, Error, FlowCtrl, Handler, async_trait};

// The CONNECT stream and its connection must move together through middleware.
#[cfg(feature = "quinn")]
pub(crate) struct PendingWebTransport {
    pub(crate) conn:
        std::sync::Mutex<salvo_http3::server::Connection<salvo_http3::quinn::Connection, Bytes>>,
    pub(crate) stream:
        salvo_http3::server::RequestStream<salvo_http3::quinn::BidiStream<Bytes>, Bytes>,
    pub(crate) raw_conn: crate::proto::quinn::Connection,
    pub(crate) handshake_timeout: Option<std::time::Duration>,
}

#[cfg(feature = "quinn")]
struct AcceptCancelGuard {
    raw_conn: Option<crate::proto::quinn::Connection>,
}

#[cfg(feature = "quinn")]
impl AcceptCancelGuard {
    fn new(raw_conn: crate::proto::quinn::Connection) -> Self {
        Self {
            raw_conn: Some(raw_conn),
        }
    }

    fn disarm(&mut self) {
        self.raw_conn = None;
    }
}

#[cfg(feature = "quinn")]
impl Drop for AcceptCancelGuard {
    fn drop(&mut self) {
        if let Some(raw_conn) = self.raw_conn.take()
            && raw_conn.close_reason().is_none()
        {
            raw_conn.close(
                crate::conn::quinn::h3_code_to_varint(
                    salvo_http3::error::Code::H3_REQUEST_CANCELLED,
                ),
                b"WebTransport session cancelled",
            );
        }
    }
}

#[cfg(feature = "matched-path")]
#[derive(Clone, Default)]
pub(crate) enum MatchedPath {
    #[default]
    Empty,
    Shared(Arc<str>),
    Owned(String),
}

#[cfg(feature = "matched-path")]
impl MatchedPath {
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Empty => "",
            Self::Shared(s) => s,
            Self::Owned(s) => s,
        }
    }

    #[inline]
    pub(crate) fn to_mut(&mut self) -> &mut String {
        if !matches!(self, Self::Owned(_)) {
            let owned = self.as_str().to_owned();
            *self = Self::Owned(owned);
        }
        let Self::Owned(s) = self else { unreachable!() };
        s
    }
}

static GLOBAL_SECURE_MAX_SIZE: AtomicUsize = AtomicUsize::new(64 * 1024);

#[cfg(feature = "cookie")]
pub(crate) fn cookies_from_headers(headers: &HeaderMap) -> CookieJar {
    // Use a deterministic First-Wins policy for duplicate cookie names in `CookieJar`.
    // While user agents serialize longer-path cookies first (RFC 6265 §5.4),
    // RFC 6265 §4.2.2 advises servers not to rely on serialization order as a
    // security guarantee (domain isolation requires `__Host-` prefixes or
    // distinct cookie names/signing keys).
    let mut cookies = CookieJar::new();
    for header in headers.get_all(http::header::COOKIE) {
        if let Ok(header) = header.to_str() {
            for pair in header.split(';').map(str::trim) {
                let Some(cookie) = crate::http::parse_cookie_with_raw_name(pair) else {
                    continue;
                };
                if cookies.get(cookie.name()).is_none() {
                    cookies.add_original(cookie);
                }
            }
        }
    }
    cookies
}

#[inline]
pub(crate) fn is_valid_http_authority(authority: &http::uri::Authority) -> bool {
    let raw = authority.as_str();
    if raw.contains('@') {
        return false;
    }
    let host = authority.host();
    if host.is_empty() {
        return false;
    }
    let rest = &raw[host.len()..];
    if rest.is_empty() {
        return true;
    }
    rest.strip_prefix(':').is_some_and(|port| {
        !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && authority.port_u16().is_some()
    })
}

#[inline]
pub(crate) fn parse_valid_host_header(value: &HeaderValue) -> Option<http::uri::Authority> {
    value
        .to_str()
        .ok()
        .and_then(|raw| raw.parse::<http::uri::Authority>().ok())
        .filter(is_valid_http_authority)
}

#[cfg(feature = "response-observers")]
type ResponseObserver = Box<dyn FnOnce(&Response) + Send>;

#[cfg(feature = "response-observers")]
pub(crate) struct ResponseObservers(Mutex<Option<Vec<ResponseObserver>>>);

#[cfg(feature = "response-observers")]
impl Default for ResponseObservers {
    fn default() -> Self {
        Self(Mutex::new(Some(Vec::new())))
    }
}

#[cfg(feature = "response-observers")]
impl ResponseObservers {
    pub(crate) fn observe(&self, res: &Response) {
        // Close registration and release the lock before invoking application code.
        let observers = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(observers) = observers {
            for observer in observers {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observer(res))).is_err()
                {
                    tracing::error!("final response observer panicked");
                }
            }
        }
    }
}

/// Returns the process-wide fallback limit for bounded request-body reads.
///
/// The initial value is 64 KiB. A request-specific limit set by [`SecureMaxSize`]
/// or [`Request::set_secure_max_size`] takes precedence over this value.
///
/// The limit applies to request body reads and form parsing, including multipart
/// file uploads.
pub fn global_secure_max_size() -> usize {
    GLOBAL_SECURE_MAX_SIZE.load(Ordering::Relaxed)
}

/// Sets the process-wide fallback limit for bounded request-body reads.
///
/// This sets the process-wide fallback limit for every request that does not
/// have a route-specific or request-specific limit. Treat this value as a
/// denial-of-service safety boundary: raising it in shared initialization code
/// raises the default body-read and form-parse limit for the whole process.
///
/// It is recommended to use the [`SecureMaxSize`] middleware or
/// [`Request::set_secure_max_size`] when only specific routes or handlers need
/// to accept larger bodies.
///
/// The value is expressed in bytes and applies to request body reads and form
/// parsing, including multipart file uploads.
pub fn set_global_secure_max_size(size: usize) {
    GLOBAL_SECURE_MAX_SIZE.store(size, Ordering::Relaxed);
}

/// Middleware that sets the maximum body size accepted by Salvo's parsing helpers.
///
/// The limit is expressed in bytes and is used by body-reading and parsing
/// methods such as [`Request::payload`], [`Request::form_data`],
/// [`Request::parse_json`], and [`Request::parse_body`]. This middleware only
/// records the limit on the request; it does not consume the body or reject a
/// request based on its `Content-Length` by itself.
///
/// Install it before any middleware or handler that reads the body. Cached raw
/// payloads and parsed forms are checked against `max_size`.
///
/// # Direct Stream Consumers
///
/// Code that consumes [`Request::take_body`] or [`Request::body_mut`] directly
/// (rather than calling bounded parsing helpers like [`Request::payload`],
/// [`Request::form_data`], or [`Request::parse_json`]) bypasses this helper-level
/// limit. Handlers or middleware that stream raw request bodies directly should
/// wrap the body with [`Request::limit_body`] or apply
/// `salvo_extra::size_limiter::max_size`.
///
/// Use this type when only part of an application needs a different limit,
/// rather than changing the process-wide fallback with
/// [`set_global_secure_max_size()`].
///
/// # Example
///
/// ```
/// use salvo_core::Router;
/// use salvo_core::http::request::SecureMaxSize;
///
/// // Body-reading helpers in this subtree may accept up to 10 MiB.
/// let uploads = Router::with_path("uploads").hoop(SecureMaxSize::new(10 * 1024 * 1024));
/// # let _ = uploads;
/// ```
#[derive(Debug, Clone, Copy)]
pub struct SecureMaxSize(
    /// The maximum number of bytes that Salvo's bounded body helpers may read.
    pub usize,
);
impl SecureMaxSize {
    /// Creates middleware with the given byte limit.
    #[must_use]
    pub fn new(size: usize) -> Self {
        Self(size)
    }
}
#[async_trait]
impl Handler for SecureMaxSize {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        _res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        req.secure_max_size = Some(self.0);
    }
}

/// Default maximum number of query key-value pairs accepted per request (`2_048`).
pub const DEFAULT_MAX_QUERY_FIELDS: usize = 2_048;

/// Middleware for configuring the maximum number of query key-value pairs
/// permitted on a [`Request`].
///
/// Requests exceeding this limit are rejected with `400 Bad Request` rather than
/// silently truncating trailing query parameters.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct MaxQueryFields(
    /// Maximum number of query key-value pairs allowed on the request.
    pub usize,
);

impl MaxQueryFields {
    /// Creates middleware enforcing `max_fields` query key-value pairs.
    ///
    /// Pass `usize::MAX` to disable the query parameter count bound.
    #[must_use]
    pub const fn new(max_fields: usize) -> Self {
        Self(max_fields)
    }
}

#[async_trait]
impl Handler for MaxQueryFields {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        req.set_max_query_fields(self.0);
        if let Err(err) = req.try_queries() {
            res.render(err.into_status_error());
            ctrl.skip_rest();
        }
    }
}

#[derive(Debug)]
pub(crate) struct CachedQueries {
    pub(crate) fields: MultiMap<String, String>,
    pub(crate) parsed_count: usize,
    pub(crate) potentially_mutated: bool,
}

impl CachedQueries {
    #[inline]
    fn exceeds(&self, raw_query: Option<&str>, limit: usize) -> bool {
        if limit == usize::MAX {
            return false;
        }
        if !self.potentially_mutated {
            return self.parsed_count > limit;
        }
        let live_count: usize = self.fields.iter_all().map(|(_, vals)| vals.len()).sum();
        live_count > limit || query_fields_exceed(raw_query, limit)
    }
}

pub(crate) fn query_fields_exceed(raw_query: Option<&str>, max_fields: usize) -> bool {
    let Some(query) = raw_query else {
        return false;
    };
    if max_fields == usize::MAX {
        return false;
    }
    query
        .as_bytes()
        .split(|&b| b == b'&')
        .filter(|part| !part.is_empty())
        .take(max_fields.saturating_add(1))
        .count()
        > max_fields
}

fn parse_bounded_queries(raw_query: Option<&str>, limit: usize) -> Result<CachedQueries, usize> {
    let mut fields = MultiMap::new();
    let mut count = 0usize;
    for (k, v) in form_urlencoded::parse(raw_query.unwrap_or_default().as_bytes()) {
        count = count.saturating_add(1);
        if count > limit {
            return Err(limit);
        }
        fields.insert(k.into_owned(), v.into_owned());
    }
    Ok(CachedQueries {
        fields,
        parsed_count: count,
        potentially_mutated: false,
    })
}

/// Represents an HTTP request.
///
/// Stores all the properties of the client's request including URI, headers, body,
/// method, cookies, path parameters, query parameters, and form data.
///
/// # Body Consumption and Caching
///
/// The request body can only be read once from the underlying stream. However, Salvo
/// provides automatic caching mechanisms to allow multiple accesses:
///
/// - [`payload()`](Request::payload) and
///   [`payload_with_max_size()`](Request::payload_with_max_size) read the body and cache it
///   internally. Subsequent calls return the cached bytes.
/// - [`form_data()`](Request::form_data) parses form data and caches the result. If the body has
///   already been consumed by `payload()`, it will use the cached bytes to parse the form.
/// - [`replace_body()`](Request::replace_body), [`take_body()`](Request::take_body), and
///   [`body_mut()`](Request::body_mut) invalidate cached payload and form data so cached data never
///   describes an old body after the body is changed.
///
/// # Size Limits
///
/// To prevent denial-of-service attacks, the request body size is limited by default to 64KB.
/// This can be configured using:
///
/// - [`set_global_secure_max_size()`] - Set the process-wide fallback limit.
/// - [`SecureMaxSize`] middleware - Set per-route limits without changing the fallback for
///   unrelated routes.
/// - [`set_secure_max_size()`](Request::set_secure_max_size) - Set per-request limits inside
///   middleware or handlers.
///
/// **Note**: Size limits apply to request body reads and form parsing, including
/// multipart file uploads. Increase the limit if you need to accept large uploads.
///
/// # Examples
///
/// ```
/// use salvo_core::http::Request;
///
/// // Create a new request
/// let req = Request::new();
/// assert_eq!(*req.method(), salvo_core::http::Method::GET);
/// ```
pub struct Request {
    // The requested URL.
    uri: Uri,
    #[cfg(feature = "fix-http1-request-uri")]
    fixed_uri: OnceLock<Uri>,
    #[cfg(feature = "fix-http1-request-uri")]
    pending_http1_host: Option<HeaderValue>,

    // The request headers.
    headers: HeaderMap,
    // Set when transport ingress observed conflicting request-target authority
    // and `Host` header values (or duplicate `Host` headers), even after
    // `reconcile_host` overwrites `headers[HOST]` per RFC 9112 §3.2.2.
    pub(crate) ambiguous_authority: bool,

    // The request body as a reader.
    pub(crate) body: ReqBody,
    pub(crate) extensions: Extensions,
    // Service owns the queue: replacing this Request cannot discard observers,
    // and retaining it cannot keep observers alive after Service cancellation.
    #[cfg(feature = "response-observers")]
    pub(crate) response_observers: Weak<ResponseObservers>,

    // The request method.
    method: Method,

    #[cfg(feature = "cookie")]
    pub(crate) cookies: OnceLock<CookieJar>,

    pub(crate) conn_ctrl: Option<ConnCtrl>,

    pub(crate) params: PathParams,

    pub(crate) queries: OnceLock<Result<CachedQueries, usize>>,
    pub(crate) form_data: tokio::sync::OnceCell<FormData>,
    pub(crate) payload: tokio::sync::OnceCell<Bytes>,
    // Set before a parsing helper takes the stream, including across cancellation.
    // Only installing a new body clears a failed read and its HTTP error class.
    body_failure: Option<BodyReadFailure>,

    /// The version of the HTTP protocol used.
    pub(crate) version: Version,
    pub(crate) scheme: Scheme,
    pub(crate) has_explicit_scheme: bool,
    pub(crate) local_addr: SocketAddr,
    pub(crate) remote_addr: SocketAddr,

    pub(crate) secure_max_size: Option<usize>,
    pub(crate) max_query_fields: Option<usize>,
    pub(crate) form_limits: FormLimits,
    #[cfg(feature = "matched-path")]
    pub(crate) matched_path: MatchedPath,
}

impl Debug for Request {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", self.method())
            .field("path", &self.uri().path())
            .field("version", &self.version())
            .field("scheme", &self.scheme())
            .field("headers", &super::DebugHeaders(self.headers()))
            // omits Extensions because not useful
            .field("body", &self.body())
            .field("local_addr", &self.local_addr)
            .field("remote_addr", &self.remote_addr)
            .finish()
    }
}

impl Default for Request {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

// Compare only headers with a live derived cache. Unrelated changes must
// preserve middleware edits to cookies and non-replayable multipart forms.
struct HeaderEdit<'a> {
    request: &'a mut Request,
    before: HeaderMap,
}

pub(crate) fn uri_and_host_conflict(uri: &Uri, headers: &HeaderMap) -> bool {
    let mut hosts = headers.get_all(http::header::HOST).iter();
    let Some(first_host) = hosts.next() else {
        return false;
    };
    if hosts.next().is_some() {
        return true;
    }
    if !first_host.is_empty()
        && let Some(authority) = uri.authority()
        && !first_host
            .as_bytes()
            .eq_ignore_ascii_case(authority.as_str().as_bytes())
    {
        return true;
    }
    false
}

fn host_headers_eq_ignore_ascii_case(a: &HeaderMap, b: &HeaderMap) -> bool {
    let mut a_iter = a.get_all(http::header::HOST).iter();
    let mut b_iter = b.get_all(http::header::HOST).iter();
    loop {
        match (a_iter.next(), b_iter.next()) {
            (Some(va), Some(vb)) if va.as_bytes().eq_ignore_ascii_case(vb.as_bytes()) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn authorities_eq_ignore_ascii_case(
    a: Option<&http::uri::Authority>,
    b: Option<&http::uri::Authority>,
) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.as_str().eq_ignore_ascii_case(b.as_str()),
        (None, None) => true,
        _ => false,
    }
}

impl std::ops::Deref for HeaderEdit<'_> {
    type Target = HeaderMap;

    fn deref(&self) -> &HeaderMap {
        &self.request.headers
    }
}

impl std::ops::DerefMut for HeaderEdit<'_> {
    fn deref_mut(&mut self) -> &mut HeaderMap {
        &mut self.request.headers
    }
}

impl Drop for HeaderEdit<'_> {
    fn drop(&mut self) {
        self.request.refresh_header_caches(&self.before);
    }
}

impl Request {
    /// Creates a new blank `Request`
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            uri: Uri::default(),
            #[cfg(feature = "fix-http1-request-uri")]
            fixed_uri: OnceLock::new(),
            #[cfg(feature = "fix-http1-request-uri")]
            pending_http1_host: None,
            headers: HeaderMap::default(),
            ambiguous_authority: false,
            body: ReqBody::default(),
            extensions: Extensions::default(),
            #[cfg(feature = "response-observers")]
            response_observers: Weak::new(),
            method: Method::default(),
            #[cfg(feature = "cookie")]
            cookies: OnceLock::new(),
            conn_ctrl: None,
            params: PathParams::new(),
            queries: OnceLock::new(),
            form_data: tokio::sync::OnceCell::new(),
            payload: tokio::sync::OnceCell::new(),
            body_failure: None,
            version: Version::default(),
            scheme: Scheme::HTTP,
            has_explicit_scheme: false,
            local_addr: SocketAddr::Unknown,
            remote_addr: SocketAddr::Unknown,
            secure_max_size: None,
            max_query_fields: None,
            form_limits: FormLimits::default(),
            #[cfg(feature = "matched-path")]
            matched_path: Default::default(),
        }
    }
    #[doc(hidden)]
    pub fn trans_proto(&self) -> TransProto {
        if self.version == Version::HTTP_3 {
            TransProto::Quic
        } else {
            TransProto::Tcp
        }
    }
    /// Creates a new `Request` from [`hyper::Request`].
    pub fn from_hyper<B>(req: hyper::Request<B>, scheme: Scheme) -> Self
    where
        B: Into<ReqBody>,
    {
        let (
            http::request::Parts {
                method,
                uri,
                version,
                headers,
                extensions,
                ..
            },
            body,
        ) = req.into_parts();

        let ambiguous_authority = uri_and_host_conflict(&uri, &headers);
        Self {
            queries: OnceLock::new(),
            uri,
            #[cfg(feature = "fix-http1-request-uri")]
            fixed_uri: OnceLock::new(),
            #[cfg(feature = "fix-http1-request-uri")]
            pending_http1_host: None,
            headers,
            ambiguous_authority,
            body: body.into(),
            extensions,
            method,
            #[cfg(feature = "response-observers")]
            response_observers: Weak::new(),
            #[cfg(feature = "cookie")]
            cookies: OnceLock::new(),
            conn_ctrl: None,
            // accept: None,
            params: PathParams::new(),
            form_data: tokio::sync::OnceCell::new(),
            payload: tokio::sync::OnceCell::new(),
            body_failure: None,
            // multipart: OnceLock::new(),
            local_addr: SocketAddr::Unknown,
            remote_addr: SocketAddr::Unknown,
            version,
            scheme,
            has_explicit_scheme: true,
            secure_max_size: None,
            max_query_fields: None,
            form_limits: FormLimits::default(),
            #[cfg(feature = "matched-path")]
            matched_path: Default::default(),
        }
    }

    /// Registers a one-shot observer of the response finalized by [`crate::Service`].
    ///
    /// Observers run in registration order after middleware, media-type checks,
    /// catchers and HEAD body removal, before transmission starts. They cannot
    /// change the response and should not block. Unwinding panics are logged and
    /// isolated so the remaining observers still run.
    /// Replacing or moving the Request does not discard registered observers.
    /// Capture any needed request metadata when registering the callback.
    ///
    /// Returns the callback unchanged when this request is not being processed
    /// by a Service, allowing middleware called directly to observe its response
    /// after `call_next` instead. If the Service future is cancelled or unwinds
    /// without producing a response, callbacks are dropped without being called;
    /// captured RAII guards can perform cancellation cleanup.
    ///
    /// Requires the `response-observers` feature, enabled automatically by `salvo-otel`.
    #[cfg(feature = "response-observers")]
    #[cfg_attr(docsrs, doc(cfg(feature = "response-observers")))]
    pub fn try_on_response<F>(&mut self, observer: F) -> Result<(), F>
    where
        F: FnOnce(&Response) + Send + 'static,
    {
        if let Some(queue) = self.response_observers.upgrade() {
            let mut pending = queue.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(observers) = pending.as_mut() {
                observers.push(Box::new(observer));
                return Ok(());
            }
        }
        Err(observer)
    }

    /// Strip the request to [`hyper::Request`].
    #[doc(hidden)]
    pub fn strip_to_hyper<QB>(&mut self) -> Result<hyper::Request<QB>, crate::Error>
    where
        QB: TryFrom<ReqBody>,
        <QB as TryFrom<ReqBody>>::Error: StdError + Send + Sync + 'static,
    {
        let mut builder = http::request::Builder::new()
            .method(self.method.clone())
            .uri(self.uri().clone())
            .version(self.version);
        if let Some(headers) = builder.headers_mut() {
            // Keep the original headers so merge_hyper can identify changes to
            // the inputs of parsed form and cookie caches. HeaderValue clones
            // share their underlying storage.
            *headers = self.headers.clone();
        }
        if let Some(extensions) = builder.extensions_mut() {
            *extensions = std::mem::take(&mut self.extensions);
        }

        // An adapter that takes a live stream and returns None has consumed it.
        // A pass-through of an already parsed body preserves its existing state.
        if !self.body.is_none() {
            self.body_failure = Some(BodyReadFailure::Consumed);
        }
        std::mem::take(&mut self.body)
            .try_into()
            .map_err(crate::Error::other)
            .and_then(|body| builder.body(body).map_err(crate::Error::other))
    }

    /// Merge data from [`hyper::Request`].
    ///
    /// Refreshes cached queries when the query changes, parsed forms when
    /// Content-Type parsing semantics change, and cookies when Cookie changes. Any body other
    /// than [`ReqBody::None`] replaces the body caches. An unchanged, already-consumed
    /// [`ReqBody::None`] preserves them across a Tower pass-through; adapters
    /// deliberately replacing a consumed body with an empty one should use
    /// `ReqBody::from("")` to distinguish it from that pass-through.
    #[doc(hidden)]
    pub fn merge_hyper(&mut self, hyper_req: hyper::Request<ReqBody>) {
        let (
            http::request::Parts {
                method,
                uri,
                version,
                headers,
                extensions,
                ..
            },
            body,
        ) = hyper_req.into_parts();

        let host_unchanged = host_headers_eq_ignore_ascii_case(&self.headers, &headers);
        let authority_replaced = uri.authority().is_some()
            && !authorities_eq_ignore_ascii_case(self.uri().authority(), uri.authority());
        let preserve_existing_ambiguity =
            self.ambiguous_authority && host_unchanged && !authority_replaced;
        if self.raw_uri().query() != uri.query() {
            self.queries = OnceLock::new();
        }
        if !body.is_none() {
            self.clear_body_cache();
            self.body_failure = None;
        }
        let before = std::mem::replace(&mut self.headers, headers);
        self.method = method;
        self.uri = uri;
        #[cfg(feature = "fix-http1-request-uri")]
        {
            self.fixed_uri = OnceLock::new();
            self.pending_http1_host = None;
        }
        self.refresh_header_caches(&before);
        self.ambiguous_authority =
            preserve_existing_ambiguity || uri_and_host_conflict(&self.uri, &self.headers);
        self.version = version;
        self.extensions = extensions;
        self.body = body;
    }

    #[inline]
    pub(crate) fn raw_uri(&self) -> &Uri {
        &self.uri
    }

    #[cfg(feature = "fix-http1-request-uri")]
    pub(crate) fn defer_http1_uri_fix(&mut self) {
        if self.uri.scheme().is_none() && self.uri.path().starts_with('/') {
            self.pending_http1_host = self.headers.get(http::header::HOST).cloned();
        }
    }

    #[cfg(feature = "fix-http1-request-uri")]
    #[inline]
    pub(crate) fn has_pending_http1_host(&self) -> bool {
        self.pending_http1_host.is_some()
    }

    #[cfg(feature = "fix-http1-request-uri")]
    #[inline]
    pub(crate) fn pending_http1_host_is_empty(&self) -> bool {
        self.pending_http1_host
            .as_ref()
            .is_some_and(HeaderValue::is_empty)
    }

    /// Returns a reference to the associated URI.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// let req = Request::default();
    /// assert_eq!(*req.uri(), *"/");
    /// ```
    #[inline]
    pub fn uri(&self) -> &Uri {
        #[cfg(feature = "fix-http1-request-uri")]
        if let Some(host) = &self.pending_http1_host {
            return self.fixed_uri.get_or_init(|| {
                if let Some(host) = parse_valid_host_header(host) {
                    let mut uri_parts = self.uri.clone().into_parts();
                    uri_parts.scheme = Some(self.scheme.clone());
                    uri_parts.authority = Some(host);
                    if let Ok(uri) = Uri::from_parts(uri_parts) {
                        return uri;
                    }
                }
                self.uri.clone()
            });
        }
        &self.uri
    }

    /// Returns a mutable reference to the associated URI.
    ///
    /// This resets cached queries. Route parameters are unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// let mut req: Request = Request::default();
    /// *req.uri_mut() = "/hello".parse().unwrap();
    /// assert_eq!(*req.uri(), *"/hello");
    /// ```
    #[inline]
    pub fn uri_mut(&mut self) -> &mut Uri {
        self.queries.take();
        self.resolve_pending_uri()
    }

    fn resolve_pending_uri(&mut self) -> &mut Uri {
        #[cfg(feature = "fix-http1-request-uri")]
        if self.pending_http1_host.is_some() {
            let resolved = self.uri().clone();
            self.uri = resolved;
            self.fixed_uri = OnceLock::new();
            self.pending_http1_host = None;
        }
        &mut self.uri
    }

    /// Set the associated URI. `queries` will be reset.
    ///
    /// **Note**: `params` will not be reset.
    #[inline]
    pub fn set_uri(&mut self, uri: Uri) {
        let authority_replaced = uri.authority().is_some()
            && !authorities_eq_ignore_ascii_case(self.uri().authority(), uri.authority());
        let preserve_existing_ambiguity = self.ambiguous_authority && !authority_replaced;
        self.uri = uri;
        #[cfg(feature = "fix-http1-request-uri")]
        {
            self.fixed_uri = OnceLock::new();
            self.pending_http1_host = None;
        }
        self.queries = OnceLock::new();
        self.ambiguous_authority =
            preserve_existing_ambiguity || uri_and_host_conflict(&self.uri, &self.headers);
    }

    /// Returns the request path normalized with the same segment-decoding and
    /// dot-segment resolution rules used by [`Router`](crate::routing::Router),
    /// or `None` when the router would reject the path as invalid (such as
    /// non-UTF-8 percent escapes, `%00`, or backslashes).
    ///
    /// Canonical origin paths borrow directly from `self.uri().path()` without
    /// allocating. Trailing slashes (other than `"/"`) and duplicate slashes
    /// are collapsed, and intra-segment `%2F` bytes remain escaped as `%2F` so
    /// single-segment values cannot spoof multi-segment prefixes.
    ///
    /// Prefer this method over `self.uri().path()` inside [`Skipper`](crate::handler::Skipper),
    /// [`Handler::hoop_when`], and access-control
    /// middleware so encoded dot-segments like `/public/%2e%2e/admin` cannot
    /// bypass prefix checks while routing to `/admin`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// let mut req = Request::default();
    /// *req.uri_mut() = "/public/%2e%2e/admin/".parse().unwrap();
    /// assert_eq!(req.normalized_path().as_deref(), Some("/admin"));
    /// ```
    #[inline]
    #[must_use]
    pub fn normalized_path(&self) -> Option<std::borrow::Cow<'_, str>> {
        crate::routing::PathState::normalize_request_path(self.uri.path())
    }

    /// Returns a reference to the associated HTTP method.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// let req = Request::default();
    /// assert_eq!(*req.method(), Method::GET);
    /// ```
    #[inline]
    pub fn method(&self) -> &Method {
        &self.method
    }

    /// Returns a mutable reference to the associated HTTP method.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// let mut request: Request = Request::default();
    /// *request.method_mut() = Method::PUT;
    /// assert_eq!(*request.method(), Method::PUT);
    /// ```
    #[inline]
    pub fn method_mut(&mut self) -> &mut Method {
        &mut self.method
    }

    /// Returns the HTTP version of the request.
    ///
    /// Common values are `HTTP/1.0`, `HTTP/1.1`, `HTTP/2.0`, and `HTTP/3.0`.
    #[inline]
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns a mutable reference to the HTTP version.
    #[inline]
    pub fn version_mut(&mut self) -> &mut Version {
        &mut self.version
    }

    /// Returns the request scheme (e.g., `http` or `https`).
    ///
    /// For requests received by a server, this is supplied by the listener,
    /// independently of the client-controlled URI scheme. Forwarded headers do
    /// not change it. Trusted proxy middleware may explicitly override it through
    /// [`scheme_mut`](Self::scheme_mut) after validating the proxy's identity.
    #[inline]
    pub fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    /// Returns a mutable reference to the request scheme.
    ///
    /// Changing this value affects security-sensitive middleware such as HTTPS
    /// redirects and automatic secure-cookie policies. Only accept an external
    /// scheme after validating the source, such as a trusted TLS-terminating proxy.
    #[inline]
    pub fn scheme_mut(&mut self) -> &mut Scheme {
        #[cfg(feature = "fix-http1-request-uri")]
        if self.pending_http1_host.is_some() {
            // Resolve the URI with the connection scheme before allowing it to change.
            let _ = self.resolve_pending_uri();
        }
        self.has_explicit_scheme = true;
        &mut self.scheme
    }

    #[doc(hidden)]
    #[inline]
    pub fn has_explicit_scheme(&self) -> bool {
        self.has_explicit_scheme
    }

    /// Returns the remote (client) socket address.
    ///
    /// This is the IP address and port of the client making the request.
    /// Note that if behind a reverse proxy, this may be the proxy's address
    /// rather than the actual client's address.
    #[inline]
    pub fn remote_addr(&self) -> &SocketAddr {
        &self.remote_addr
    }

    /// Returns a mutable reference to the remote socket address.
    #[inline]
    pub fn remote_addr_mut(&mut self) -> &mut SocketAddr {
        &mut self.remote_addr
    }

    /// Returns the local (server) socket address.
    ///
    /// This is the IP address and port that the server is listening on
    /// for this connection.
    #[inline]
    pub fn local_addr(&self) -> &SocketAddr {
        &self.local_addr
    }

    /// Returns a mutable reference to the local socket address.
    #[inline]
    pub fn local_addr_mut(&mut self) -> &mut SocketAddr {
        &mut self.local_addr
    }

    cfg_feature! {
        #![feature = "matched-path"]

        /// Get matched path.
        #[inline]
        pub fn matched_path(&self) -> &str {
            self.matched_path.as_str()
        }
        /// Get mutable matched path.
        #[inline]
        pub fn matched_path_mut(&mut self) -> &mut String {
            self.matched_path.to_mut()
        }
    }

    /// Returns a reference to the associated header field map.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// let req = Request::default();
    /// assert!(req.headers().is_empty());
    /// ```
    #[inline]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Returns `true` if the request arrived with conflicting request-target authority
    /// and `Host` header values (for example an HTTP/1.1 absolute-form request whose
    /// URI authority differed from `Host`) or duplicate `Host` headers, and that
    /// ambiguity has not been resolved by rewriting both inputs consistently.
    #[inline]
    #[must_use]
    pub fn has_ambiguous_authority(&self) -> bool {
        self.ambiguous_authority
    }

    /// Returns a guard for editing request headers. Dropping the guard invalidates
    /// parsed cookies and form data if their input headers changed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// # use salvo_core::http::header::*;
    /// let mut req: Request = Request::default();
    /// req.headers_mut()
    ///     .insert(HOST, HeaderValue::from_static("world"));
    /// assert!(!req.headers().is_empty());
    /// ```
    #[inline]
    pub fn headers_mut(&mut self) -> impl std::ops::DerefMut<Target = HeaderMap> + '_ {
        let mut before = HeaderMap::new();
        if self.ambiguous_authority
            || self.uri.authority().is_some()
            || self.headers.contains_key(http::header::HOST)
        {
            for value in self.headers.get_all(http::header::HOST) {
                before.append(http::header::HOST, value.clone());
            }
        }
        if self.form_data.get().is_some() {
            for value in self.headers.get_all(CONTENT_TYPE) {
                before.append(CONTENT_TYPE, value.clone());
            }
        }
        #[cfg(feature = "cookie")]
        if self.cookies.get().is_some() {
            for value in self.headers.get_all(http::header::COOKIE) {
                before.append(http::header::COOKIE, value.clone());
            }
        }
        HeaderEdit {
            request: self,
            before,
        }
    }

    fn refresh_header_caches(&mut self, before: &HeaderMap) {
        if !host_headers_eq_ignore_ascii_case(&self.headers, before) {
            self.ambiguous_authority = uri_and_host_conflict(&self.uri, &self.headers);
        }
        if self.form_data.get().is_some()
            && self.headers.get_all(CONTENT_TYPE) != before.get_all(CONTENT_TYPE)
            && !same_form_content_type(&self.headers, before)
        {
            self.form_data.take();
        }
        #[cfg(feature = "cookie")]
        if self.cookies.get().is_some()
            && self.headers.get_all(http::header::COOKIE) != before.get_all(http::header::COOKIE)
        {
            self.cookies.take();
        }
    }

    /// Get header with supplied name and try to parse to a 'T'.
    ///
    /// Returns `None` if failed or not found.
    #[inline]
    pub fn header<'de, T>(&'de self, key: impl AsHeaderName) -> Option<T>
    where
        T: Deserialize<'de>,
    {
        self.try_header(key).ok()
    }

    /// Try to get header with supplied name and try to parse to a 'T'.
    #[inline]
    pub fn try_header<'de, T>(&'de self, key: impl AsHeaderName) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        let all = self.headers.get_all(key);
        let values = all.iter().filter_map(|v| v.to_str().ok());
        match from_header_multi_val(values) {
            Ok(val) => Ok(val),
            Err(err) => {
                if let Some(first) = all.iter().next()
                    && let Some(name) = self
                        .headers
                        .iter()
                        .find_map(|(name, val)| std::ptr::eq(val, first).then(|| name.as_str()))
                {
                    let values = all.iter().filter_map(|v| v.to_str().ok());
                    return from_header_multi_val_with_key(name, values).map_err(Into::into);
                }
                Err(err.into())
            }
        }
    }

    /// Modify a header for this request.
    ///
    /// When `overwrite` is set to `true`, If the header is already present, the value will be
    /// replaced. When `overwrite` is set to `false`, The new header is always appended to the
    /// request, even if the header already exists.
    pub fn add_header<N, V>(
        &mut self,
        name: N,
        value: V,
        overwrite: bool,
    ) -> crate::Result<&mut Self>
    where
        N: IntoHeaderName,
        V: TryInto<HeaderValue>,
    {
        let value = value
            .try_into()
            .map_err(|_| Error::Other("invalid header value".into()))?;
        if overwrite {
            self.headers_mut().insert(name, value);
        } else {
            self.headers_mut().append(name, value);
        }
        Ok(self)
    }

    /// Returns a reference to the associated HTTP body.
    ///
    /// # Note
    ///
    /// The body can only be read once from the underlying stream. For most use cases,
    /// prefer using [`payload()`](Request::payload) or [`form_data()`](Request::form_data)
    /// which handle caching automatically.
    #[inline]
    pub fn body(&self) -> &ReqBody {
        &self.body
    }

    /// Returns a mutable reference to the associated HTTP body.
    ///
    /// # Note
    ///
    /// This clears cached payload and form data before exposing mutable body access.
    /// An earlier body read failure remains until a new body is installed.
    #[inline]
    pub fn body_mut(&mut self) -> &mut ReqBody {
        self.discard_body();
        &mut self.body
    }

    /// Replaces the body with a new value and returns the old body.
    ///
    /// This is useful when you need to transform or wrap the request body.
    ///
    /// This clears cached payload and form data so subsequent calls to
    /// [`payload()`](Request::payload) and [`form_data()`](Request::form_data)
    /// read from the new body.
    /// Use `ReqBody::from("")` to install an empty body. `ReqBody::None` does not
    /// clear an earlier failure when no replacement stream was installed.
    #[inline]
    pub fn replace_body(&mut self, body: ReqBody) -> ReqBody {
        self.discard_body();
        if !body.is_none() {
            self.body_failure = None;
        }
        std::mem::replace(&mut self.body, body)
    }

    fn discard_body(&mut self) {
        if !self.body.is_none() {
            self.body_failure = Some(BodyReadFailure::Consumed);
        } else if self.payload.get().is_some() || self.form_data.get().is_some() {
            // Retain earlier errors, particularly TooLarge, if an accessor
            // invalidates a replayable payload after a failed form parse.
            self.body_failure.get_or_insert(BodyReadFailure::Consumed);
        }
        self.clear_body_cache();
    }

    #[inline]
    fn clear_body_cache(&mut self) {
        self.payload = tokio::sync::OnceCell::new();
        self.form_data = tokio::sync::OnceCell::new();
    }

    /// Takes the body from the request, leaving [`ReqBody::None`] in its place.
    ///
    /// This consumes the body and clears cached payload and form data so later
    /// reads cannot observe data from the old body.
    /// An earlier failed or cancelled read remains until a new body is installed.
    ///
    /// # When to Use
    ///
    /// - When forwarding the request body to another service
    /// - When you need ownership of the body stream
    /// - When implementing custom body processing
    ///
    /// # Note
    ///
    /// Methods like [`payload()`](Request::payload) and [`form_data()`](Request::form_data)
    /// manage their own internal body consumption while building fresh cache entries.
    #[inline]
    pub fn take_body(&mut self) -> ReqBody {
        self.replace_body(ReqBody::None)
    }

    /// Takes the body for forwarding, reusing bytes cached by [`payload()`](Self::payload).
    ///
    /// Unread bodies remain streams. This clears the body caches, just like
    /// [`take_body()`](Self::take_body). If the stream was consumed without
    /// retaining raw bytes (for example by parsing multipart form data),
    /// forwarding fails regardless of the framing headers. URL-encoded forms
    /// retain their raw bytes;
    /// call `payload()` before parsing a multipart form to retain its bytes
    /// for forwarding. A deliberately empty replacement should use
    /// `ReqBody::from("")` rather than `ReqBody::None`.
    /// Direct reads through [`body_mut()`](Self::body_mut) are not cached;
    /// middleware doing so must replace the body with the bytes to forward.
    pub fn take_body_for_forwarding(&mut self) -> crate::Result<ReqBody> {
        if self.body.is_none() {
            if let Some(bytes) = self.payload.get().cloned() {
                self.discard_body();
                return Ok(ReqBody::Once(bytes));
            }
            if self.body_failure.is_some() {
                return Err(crate::Error::other(
                    "request body was consumed without a cached payload",
                ));
            }
        }
        Ok(self.take_body())
    }

    /// Returns a reference to the associated extensions.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// let req = Request::default();
    /// assert!(req.extensions().get::<i32>().is_none());
    /// ```
    #[inline]
    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Returns a reference to the connection lifecycle controller attached to this request, if any.
    #[inline]
    #[must_use]
    pub fn conn_ctrl(&self) -> Option<&ConnCtrl> {
        self.conn_ctrl.as_ref()
    }

    /// Returns a mutable reference to the connection lifecycle controller attached to this request,
    /// if any.
    #[inline]
    #[must_use]
    pub fn conn_ctrl_mut(&mut self) -> Option<&mut ConnCtrl> {
        self.conn_ctrl.as_mut()
    }

    /// Replaces the connection lifecycle controller attached to this request.
    #[inline]
    pub fn set_conn_ctrl(&mut self, conn_ctrl: Option<ConnCtrl>) {
        self.conn_ctrl = conn_ctrl;
    }

    /// Borrows TLS metadata from the connection serving this request.
    ///
    /// Available after a successful handshake on `RustlsListener`,
    /// Rustls-backed `QuinnListener`, `OpensslListener`, and `NativeTlsListener`
    /// connections, including TLS without client authentication (`native-tls` 0.2
    /// does not expose the negotiated SNI server name). An empty
    /// [`peer_certificates`](crate::conn::TlsInfo::peer_certificates) slice means
    /// no client certificate was supplied. Returns `None` for plain HTTP and
    /// requests without connection metadata (such as TestClient).
    ///
    /// The certificates describe the direct TLS peer. If a proxy terminates TLS,
    /// they do not describe the original client. Reading this information performs
    /// no certificate parsing, allocation, or certificate copying.
    ///
    /// ```
    /// # use salvo_core::Request;
    /// let req = Request::new();
    /// assert!(req.tls_info().is_none());
    /// ```
    #[must_use]
    pub fn tls_info(&self) -> Option<&crate::conn::TlsInfo> {
        self.conn_ctrl.as_ref()?.tls_info()
    }

    /// Sets the maximum allowed body size for this request.
    ///
    /// This overrides both the global default and any value set by the
    /// [`SecureMaxSize`] middleware for this specific request. Prefer this or
    /// [`SecureMaxSize`] when only one request path needs a larger body limit;
    /// avoid raising the global fallback for route-specific upload needs.
    ///
    /// # Arguments
    ///
    /// * `size` - Maximum body size in bytes.
    ///
    /// # Note
    ///
    /// This limit applies to request body reads and form parsing, including
    /// multipart file uploads. Increase the limit if you need to accept large uploads.
    pub fn set_secure_max_size(&mut self, size: usize) {
        self.secure_max_size = Some(size);
    }

    /// Wraps the request body in a streaming size limit and also sets the
    /// request's secure max size.
    ///
    /// This is useful for middleware that must enforce the limit even when a
    /// downstream handler reads the body stream directly instead of using
    /// [`payload()`](Request::payload) or [`form_data()`](Request::form_data).
    #[inline]
    pub fn limit_body(&mut self, max_size: usize) {
        self.set_secure_max_size(max_size);
        if self
            .payload
            .get()
            .is_some_and(|cached| cached.len() > max_size)
            || self
                .form_data
                .get()
                .is_some_and(|form| form.input_bytes > max_size)
        {
            self.clear_body_cache();
            self.body_failure = Some(BodyReadFailure::TooLarge);
            return;
        }
        if self.body.is_none() {
            return;
        }

        let body = self.take_body();
        self.replace_body(ReqBody::Boxed {
            inner: Box::pin(Limited::new(body, max_size)),
            fuse_config: None,
        });
    }

    /// Returns the maximum allowed body size for this request.
    ///
    /// Returns the request-specific limit if set via
    /// [`set_secure_max_size()`](Request::set_secure_max_size) or [`SecureMaxSize`] middleware,
    /// otherwise returns the global default (64KB).
    pub fn secure_max_size(&self) -> usize {
        self.secure_max_size.unwrap_or_else(global_secure_max_size)
    }

    /// Sets multipart part, file, and per-part header count limits for every form access.
    ///
    /// Defaults to 128 total parts, 32 file parts, and 32 raw header lines per part.
    /// Set limits before parsing to also bound resource consumption during the initial read.
    /// Use [`FormLimits`] as middleware to configure a route subtree.
    pub fn set_form_limits(&mut self, limits: FormLimits) {
        self.form_limits = limits;
    }

    /// Returns the multipart part, file, and per-part header count limits for this request.
    pub fn form_limits(&self) -> FormLimits {
        self.form_limits
    }

    cfg_feature! {
        #![feature = "quinn"]

        #[inline]
        fn is_wt_connect(&self) -> bool {
            let protocol = self.extensions().get::<salvo_http3::ext::Protocol>();
            matches!((self.method(), protocol), (&Method::CONNECT, Some(p)) if p == &salvo_http3::ext::Protocol::WEB_TRANSPORT)
        }

        /// Get the underlying Quinn connection for a WebTransport request.
        ///
        /// Returns a cheap clone of the connection handle while handling a
        /// WebTransport `CONNECT` request. It can be used to inspect QUIC-level
        /// state, such as [`quinn::Connection::stats`](crate::proto::quinn::Connection::stats).
        #[inline]
        pub fn quinn_connection(&self) -> Option<crate::proto::quinn::Connection> {
            self.extensions.get::<crate::proto::quinn::Connection>().cloned()
        }

        /// Try to get a WebTransport session from the request.
        ///
        /// Enforces the connection's WebTransport handshake timeout while waiting for the
        /// peer's HTTP/3 `SETTINGS` frame. Once the session is accepted, the establishment
        /// deadline is cleared and does not restrict the lifetime of the session.
        pub async fn web_transport_mut(&mut self) -> Result<&mut crate::proto::WebTransportSession<salvo_http3::quinn::Connection, Bytes>, crate::Error> {
            type Session = crate::proto::WebTransportSession<salvo_http3::quinn::Connection, Bytes>;

            if !self.is_wt_connect() {
                return Err(crate::Error::Other("no web transport".into()));
            }
            if self.extensions.get::<Arc<Session>>().is_none() {
                let upgrade = salvo_http3::webtransport::server::ConnectRequest::new(
                    self.method(),
                    self.extensions().get(),
                )?;
                let pending = self.extensions.remove::<Arc<PendingWebTransport>>()
                    .ok_or_else(|| crate::Error::Other("missing WebTransport upgrade".into()))?;
                let pending = Arc::try_unwrap(pending).map_err(|pending| {
                    self.extensions.insert(pending);
                    crate::Error::Other("WebTransport upgrade is still shared".into())
                })?;
                let PendingWebTransport {
                    conn,
                    stream,
                    raw_conn,
                    handshake_timeout,
                } = pending;
                let conn = conn.into_inner()
                    .map_err(|_| crate::Error::Other("invalid WebTransport connection".into()))?;
                let conn_ctrl = self.conn_ctrl.clone();
                // Pin `accept` outside `tokio::select!` and declare `accept_guard` *after* it so
                // our explicit close code (`H3_SETTINGS_ERROR` on timeout, `H3_REQUEST_CANCELLED`
                // on cancellation) runs before `h3::server::Connection::drop` sends `H3_NO_ERROR`.
                let accept = Session::accept(upgrade, stream, conn);
                tokio::pin!(accept);
                let mut accept_guard = AcceptCancelGuard::new(raw_conn.clone());
                let accept_result = tokio::select! {
                    biased;
                    _ = async {
                        if let Some(ctrl) = &conn_ctrl {
                            let _ = ctrl.aborted().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        accept_guard.disarm();
                        if raw_conn.close_reason().is_none() {
                            raw_conn.close(0u32.into(), b"aborted by handler");
                        }
                        return Err(crate::Error::Io(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "WebTransport connection aborted",
                        )));
                    }
                    result = &mut accept => result,
                    _ = async {
                        match handshake_timeout {
                            Some(timeout) => tokio::time::sleep(timeout).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        accept_guard.disarm();
                        if raw_conn.close_reason().is_none() {
                            raw_conn.close(
                                crate::conn::quinn::h3_code_to_varint(
                                    salvo_http3::error::Code::H3_SETTINGS_ERROR,
                                ),
                                b"WebTransport SETTINGS timed out",
                            );
                        }
                        return Err(crate::Error::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "WebTransport session establishment timed out",
                        )));
                    }
                };
                accept_guard.disarm();
                let session = match accept_result {
                    Ok(session) => session,
                    Err(err) => {
                        if raw_conn.close_reason().is_none() {
                            #[allow(clippy::unneeded_struct_pattern)]
                            match &err {
                                salvo_http3::error::StreamError::ConnectionError(
                                    salvo_http3::error::ConnectionError::Local {
                                        error:
                                            salvo_http3::error::LocalError::Application {
                                                code,
                                                reason,
                                                ..
                                            },
                                        ..
                                    },
                                ) => {
                                    raw_conn.close(
                                        crate::conn::quinn::h3_code_to_varint(*code),
                                        reason.as_bytes(),
                                    );
                                }
                                _ => {
                                    raw_conn.close(
                                        crate::conn::quinn::h3_code_to_varint(
                                            salvo_http3::error::Code::H3_REQUEST_CANCELLED,
                                        ),
                                        b"WebTransport session establishment failed",
                                    );
                                }
                            }
                        }
                        return Err(err.into());
                    }
                };
                self.extensions.insert(Arc::new(session));
            }
            self.extensions.get_mut::<Arc<Session>>()
                .and_then(Arc::get_mut)
                .ok_or_else(|| crate::Error::Other("WebTransport session is still shared".into()))
        }
    }

    /// Returns a mutable reference to the associated extensions.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_core::http::*;
    /// # use salvo_core::http::header::*;
    /// let mut req = Request::default();
    /// req.extensions_mut().insert("hello");
    /// assert_eq!(req.extensions().get(), Some(&"hello"));
    /// ```
    #[inline]
    pub fn extensions_mut(&mut self) -> &mut Extensions {
        &mut self.extensions
    }

    /// Returns all MIME types from the `Accept` header.
    ///
    /// Parses the `Accept` header and returns a list of MIME types the client
    /// is willing to accept. Returns an empty vector if the header is missing
    /// or cannot be parsed.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // For Accept: text/html, application/json
    /// let types = req.accept();
    /// // types = [text/html, application/json]
    /// ```
    pub fn accept(&self) -> Vec<Mime> {
        self.headers
            .get(ACCEPT)
            .and_then(|h| h.to_str().ok())
            .map(|accept| {
                accept
                    .split(',')
                    .filter_map(|p| p.trim().parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns the first MIME type from the `Accept` header.
    ///
    /// This is typically the client's most preferred content type.
    /// Returns `None` if the `Accept` header is missing or empty.
    #[inline]
    pub fn first_accept(&self) -> Option<Mime> {
        self.headers
            .get(ACCEPT)
            .and_then(|h| h.to_str().ok())
            .and_then(|accept| accept.split(',').find_map(|p| p.trim().parse().ok()))
    }

    /// Returns the `Content-Type` header value as a [`Mime`] type.
    ///
    /// Returns `None` if the header is missing or cannot be parsed.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// if let Some(ct) = req.content_type() {
    ///     if ct.subtype() == mime::JSON {
    ///         // Handle JSON request
    ///     }
    /// }
    /// ```
    #[inline]
    pub fn content_type(&self) -> Option<Mime> {
        self.headers
            .get(CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|v| v.parse().ok())
    }

    cfg_feature! {
        #![feature = "cookie"]
        /// Get `CookieJar` reference, parsing request `Cookie` headers lazily on first access.
        #[inline]
        pub fn cookies(&self) -> &CookieJar {
            self.cookies
                .get_or_init(|| cookies_from_headers(&self.headers))
        }
        /// Get `CookieJar` mutable reference.
        #[inline]
        pub fn cookies_mut(&mut self) -> &mut CookieJar {
            let _ = self.cookies();
            self.cookies
                .get_mut()
                .expect("cookies should be initialized")
        }
        /// Get `Cookie` from cookies.
        /// Names match the original wire identifier without percent-decoding;
        /// values retain percent-decoding for compatibility.
        #[inline]
        pub fn cookie<T>(&self, name: T) -> Option<&Cookie<'static>>
        where
            T: AsRef<str>,
        {
            self.cookies().get(name.as_ref())
        }
    }
    /// Get params reference.
    #[inline]
    pub fn params(&self) -> &PathParams {
        &self.params
    }
    /// Get params mutable reference.
    #[inline]
    pub fn params_mut(&mut self) -> &mut PathParams {
        &mut self.params
    }

    /// Get param value from params.
    ///
    /// Returns `None` both when the key does not exist **and** when the value is
    /// present but fails to deserialize to `T` — the two cases are
    /// indistinguishable here. Use [`try_param()`](Request::try_param) when you
    /// need to tell them apart or propagate the error with `?`, or declare a
    /// strongly-typed extractor (see [`Extractible`])
    /// to move parsing and validation out of the handler body entirely.
    #[inline]
    pub fn param<'de, T>(&'de self, key: &str) -> Option<T>
    where
        T: Deserialize<'de>,
    {
        self.try_param(key).ok()
    }

    /// Try to get param value from params.
    ///
    /// Unlike [`param()`](Request::param), a missing key and a failed parse are
    /// reported as distinct [`ParseError`]s, so this is the `?`-friendly variant.
    #[inline]
    pub fn try_param<'de, T>(&'de self, key: &str) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        self.params
            .get(key)
            .ok_or(ParseError::NotExist)
            .and_then(|v| from_str_val_with_key(key, v).map_err(Into::into))
    }

    /// Get queries reference.
    ///
    /// Prefer [`try_queries()`](Self::try_queries) when validating uninspected
    /// requests directly so exceeding [`max_query_fields()`](Self::max_query_fields)
    /// is surfaced as [`ParseError::QueryFieldsExceeded`]. Requests dispatched
    /// through [`Service`](crate::Service) or [`MaxQueryFields`] are rejected
    /// with `400 Bad Request` before handlers execute whenever the query
    /// parameter count exceeds the configured limit.
    pub fn queries(&self) -> &MultiMap<String, String> {
        static EMPTY_QUERIES: OnceLock<MultiMap<String, String>> = OnceLock::new();
        self.try_queries()
            .unwrap_or_else(|_| EMPTY_QUERIES.get_or_init(MultiMap::new))
    }

    /// Fallibly parse and return the query parameter map, returning
    /// [`ParseError::QueryFieldsExceeded`] if the query string contains more
    /// key-value pairs than [`max_query_fields()`](Self::max_query_fields).
    pub fn try_queries(&self) -> ParseResult<&MultiMap<String, String>> {
        let limit = self.max_query_fields();
        let raw_query = self.uri.query();
        match self
            .queries
            .get_or_init(|| parse_bounded_queries(raw_query, limit))
        {
            Ok(cached) if cached.exceeds(raw_query, limit) => {
                Err(ParseError::QueryFieldsExceeded { limit })
            }
            Ok(cached) => Ok(&cached.fields),
            Err(_) => Err(ParseError::QueryFieldsExceeded { limit }),
        }
    }

    /// Returns the maximum number of query key-value pairs permitted on this request.
    ///
    /// Defaults to [`DEFAULT_MAX_QUERY_FIELDS`] (`2_048`).
    #[inline]
    #[must_use]
    pub fn max_query_fields(&self) -> usize {
        self.max_query_fields.unwrap_or(DEFAULT_MAX_QUERY_FIELDS)
    }

    /// Sets the maximum number of query key-value pairs permitted on this request.
    ///
    /// Pass `usize::MAX` to disable the query parameter count limit for this request.
    #[inline]
    pub fn set_max_query_fields(&mut self, max_fields: usize) {
        self.max_query_fields = Some(max_fields);
        if matches!(self.queries.get(), Some(Err(failed_limit)) if max_fields > *failed_limit) {
            self.queries = OnceLock::new();
        }
    }

    pub(crate) fn query_limit_error(&self) -> Option<ParseError> {
        let limit = self.max_query_fields();
        let raw_query = self.uri.query();
        match self.queries.get()? {
            Ok(cached) if cached.exceeds(raw_query, limit) => {
                Some(ParseError::QueryFieldsExceeded { limit })
            }
            Err(_) => Some(ParseError::QueryFieldsExceeded { limit }),
            Ok(_) => None,
        }
    }

    /// Get mutable queries reference.
    pub fn queries_mut(&mut self) -> &mut MultiMap<String, String> {
        let limit = self.max_query_fields();
        if self.queries.get().is_none() {
            let init =
                parse_bounded_queries(self.uri.query(), limit).unwrap_or_else(|_| CachedQueries {
                    fields: MultiMap::new(),
                    parsed_count: 0,
                    potentially_mutated: true,
                });
            let _ = self.queries.set(Ok(init));
        }
        if matches!(self.queries.get(), Some(Err(_))) {
            self.queries = OnceLock::new();
            let _ = self.queries.set(Ok(CachedQueries {
                fields: MultiMap::new(),
                parsed_count: 0,
                potentially_mutated: true,
            }));
        }
        let cached = self
            .queries
            .get_mut()
            .and_then(|res| res.as_mut().ok())
            .expect("queries should be initialized");
        cached.potentially_mutated = true;
        &mut cached.fields
    }

    /// Gets a query parameter value by key, deserializing it to type `T`.
    ///
    /// Returns `None` if the key doesn't exist or deserialization fails.
    /// For error details, use [`try_query()`](Request::try_query) instead.
    ///
    /// # Type Coercion
    ///
    /// The value is deserialized from a string, so numeric types, booleans,
    /// and other `Deserialize` implementations are supported.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // URL: /search?page=2&limit=10
    /// let page: u32 = req.query("page").unwrap_or(1);
    /// let tags: Vec<String> = req.query("tags").unwrap_or_default();
    /// ```
    #[inline]
    pub fn query<'de, T>(&'de self, key: &str) -> Option<T>
    where
        T: Deserialize<'de>,
    {
        self.try_query(key).ok()
    }

    /// Tries to get a query parameter value by key.
    ///
    /// Returns a [`ParseResult`] with either the deserialized value or an error
    /// indicating why parsing failed.
    #[inline]
    pub fn try_query<'de, T>(&'de self, key: &str) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        self.try_queries()?
            .get_vec(key)
            .ok_or(ParseError::NotExist)
            .and_then(|vs| from_str_multi_val_with_key(key, vs).map_err(Into::into))
    }

    /// Gets a form field value by key, deserializing it to type `T`.
    ///
    /// Returns `None` if the key doesn't exist or deserialization fails.
    /// For error details, use [`try_form()`](Request::try_form) instead.
    ///
    /// This method parses the request body as form data on first call
    /// (see [`form_data()`](Request::form_data) for caching behavior).
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let username: String = req.form("username").await.unwrap_or_default();
    /// ```
    #[inline]
    pub async fn form<'de, T>(&'de mut self, key: &str) -> Option<T>
    where
        T: Deserialize<'de>,
    {
        self.try_form(key).await.ok()
    }

    /// Tries to get a form field value by key.
    ///
    /// Returns a [`ParseResult`] with either the deserialized value or an error
    /// indicating why parsing failed.
    #[inline]
    pub async fn try_form<'de, T>(&'de mut self, key: &str) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        self.form_data()
            .await
            .and_then(|ps| ps.fields.get_vec(key).ok_or(ParseError::NotExist))
            .and_then(|vs| from_str_multi_val_with_key(key, vs).map_err(Into::into))
    }

    /// Gets a value from form data first, falling back to query parameters.
    ///
    /// Checks the form body for the key first. If not found, checks query parameters.
    /// Returns `None` if the key doesn't exist in either location.
    ///
    /// # Use Case
    ///
    /// Useful when a parameter can come from either a form submission or URL query string,
    /// with form data taking precedence.
    #[inline]
    pub async fn form_or_query<'de, T>(&'de mut self, key: &str) -> Option<T>
    where
        T: Deserialize<'de>,
    {
        self.try_form_or_query(key).await.ok()
    }

    /// Tries to get a value from form data first, falling back to query parameters.
    ///
    /// Returns a [`ParseResult`] with either the deserialized value or an error.
    #[inline]
    pub async fn try_form_or_query<'de, T>(&'de mut self, key: &str) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        match self.form_data().await {
            Ok(form) if form.fields.contains_key(key) => self.try_form(key).await,
            Ok(_) | Err(ParseError::NotFormData) => self.try_query(key),
            Err(error) => Err(error),
        }
    }

    /// Gets a value from query parameters first, falling back to form data.
    ///
    /// Checks query parameters for the key first. If not found, checks the form body.
    /// Returns `None` if the key doesn't exist in either location.
    ///
    /// # Use Case
    ///
    /// Useful when a parameter can come from either URL query string or form submission,
    /// with query parameters taking precedence.
    #[inline]
    pub async fn query_or_form<'de, T>(&'de mut self, key: &str) -> Option<T>
    where
        T: Deserialize<'de>,
    {
        self.try_query_or_form(key).await.ok()
    }

    /// Tries to get a value from query parameters first, falling back to form data.
    ///
    /// Returns a [`ParseResult`] with either the deserialized value or an error.
    #[inline]
    pub async fn try_query_or_form<'de, T>(&'de mut self, key: &str) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        if self.try_queries()?.contains_key(key) {
            self.try_query(key)
        } else {
            self.try_form(key).await
        }
    }

    cfg_feature! {
        #![feature = "multipart"]

        /// Gets an uploaded file by form field name.
        ///
        /// Returns the first file uploaded with the given field name, or `None`
        /// if no file was uploaded with that name.
        ///
        /// # Examples
        ///
        /// ```ignore
        /// if let Some(file) = req.file("avatar").await {
        ///     let filename = file.name().unwrap_or("unknown");
        ///     let content_type = file.content_type();
        /// }
        /// ```
        #[inline]
        pub async fn file(&mut self, key: &str) -> Option<&FilePart> {
            self.try_file(key).await.ok().flatten()
        }

        /// Tries to get an uploaded file by form field name.
        ///
        /// Returns a [`ParseResult`] containing `Option<&FilePart>`.
        /// The outer result indicates if form parsing succeeded;
        /// the inner option indicates if a file with that key exists.
        #[inline]
        pub async fn try_file(&mut self, key: &str) -> ParseResult<Option<&FilePart>> {
            self.form_data().await.map(|ps| ps.files.get(key))
        }

        /// Gets the first uploaded file from the request.
        ///
        /// Useful when you only expect a single file upload and don't care about the field name.
        /// Returns `None` if no files were uploaded.
        #[inline]
        pub async fn first_file(&mut self) -> Option<&FilePart> {
            self.try_first_file().await.ok().flatten()
        }

        /// Tries to get the first uploaded file from the request.
        #[inline]
        pub async fn try_first_file(&mut self) -> ParseResult<Option<&FilePart>> {
            self.form_data()
                .await
                .map(|ps| ps.files.iter().next().map(|(_, f)| f))
        }

        /// Gets all files uploaded with the given form field name.
        ///
        /// HTML forms with `<input type="file" name="docs" multiple>` can upload
        /// multiple files under the same field name. This method returns all of them.
        ///
        /// Returns `None` if no files were uploaded with that name.
        #[inline]
        pub async fn files(&mut self, key: &str) -> Option<&Vec<FilePart>> {
            self.try_files(key).await.ok().flatten()
        }

        /// Tries to get all files uploaded with the given form field name.
        #[inline]
        pub async fn try_files(&mut self, key: &str) -> ParseResult<Option<&Vec<FilePart>>> {
            self.form_data().await.map(|ps| ps.files.get_vec(key))
        }

        /// Gets all uploaded files from the request, regardless of field name.
        ///
        /// Returns an empty vector if no files were uploaded.
        #[inline]
        pub async fn all_files(&mut self) -> Vec<&FilePart> {
            self.try_all_files().await.unwrap_or_default()
        }

        /// Tries to get all uploaded files from the request.
        #[inline]
        pub async fn try_all_files(&mut self) -> ParseResult<Vec<&FilePart>> {
            self.form_data()
                .await
                .map(|ps| ps.files.flat_iter().map(|(_, f)| f).collect())
        }
    }

    /// Get request payload as raw bytes with the default size limit.
    ///
    /// Reads the entire request body into memory and caches it. The default size limit
    /// is determined by [`secure_max_size()`](Request::secure_max_size) (64KB by default).
    ///
    /// # Caching Behavior
    ///
    /// The payload is cached after the first call, so subsequent calls return the
    /// cached bytes without re-reading the body. This allows both middleware and
    /// handlers to access the raw body data.
    ///
    /// # Errors
    ///
    /// Returns an error if the body exceeds the size limit or if reading fails.
    /// A failed or cancelled read, or a direct multipart parse without cached
    /// raw bytes, consumes the stream; later payload reads return an error too.
    /// A size-limit error remains [`ParseError::PayloadTooLarge`] on later reads.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let bytes = req.payload().await?;
    /// println!("Body length: {}", bytes.len());
    /// ```
    #[inline]
    pub async fn payload(&mut self) -> ParseResult<&Bytes> {
        self.payload_with_max_size(self.secure_max_size()).await
    }

    /// Get request payload as raw bytes with a custom size limit.
    ///
    /// Similar to [`payload()`](Request::payload), but allows specifying a custom
    /// maximum size limit instead of using the default.
    ///
    /// # Arguments
    ///
    /// * `max_size` - Maximum allowed body size in bytes. If the body exceeds this limit, an error
    ///   is returned.
    ///
    /// # Caching Behavior
    ///
    /// The payload is cached after the first successful read. Once cached, the
    /// `max_size` parameter is checked on every call.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Allow up to 1MB payload
    /// let bytes = req.payload_with_max_size(1024 * 1024).await?;
    /// ```
    #[inline]
    pub async fn payload_with_max_size(&mut self, max_size: usize) -> ParseResult<&Bytes> {
        if let Some(cached_len) = self.payload.get().map(Bytes::len) {
            if cached_len > max_size {
                return Err(ParseError::PayloadTooLarge);
            }
        } else {
            self.ensure_body_available()?;
            if hyper::body::Body::size_hint(&self.body).lower() > max_size as u64 {
                self.body = ReqBody::None;
                self.body_failure = Some(BodyReadFailure::TooLarge);
                return Err(ParseError::PayloadTooLarge);
            }
            self.body_failure = Some(BodyReadFailure::Consumed);
            let body = std::mem::replace(&mut self.body, ReqBody::None);
            match Limited::new(body, max_size).collect().await {
                Ok(collected) => {
                    let _ = self.payload.set(collected.to_bytes());
                    self.body_failure = None;
                }
                Err(error) => {
                    let error = if is_length_limit_error(error.as_ref()) {
                        ParseError::PayloadTooLarge
                    } else {
                        ParseError::other(error)
                    };
                    self.body_failure = Some(BodyReadFailure::of(&error));
                    return Err(error);
                }
            }
        }
        Ok(self
            .payload
            .get()
            .expect("payload cache should be initialized"))
    }

    fn ensure_body_available(&mut self) -> ParseResult<()> {
        if !self.body.is_none() {
            // A replacement may have been installed through body_mut(). Merely
            // borrowing an already-consumed body must not reset the failure.
            self.body_failure = None;
        } else if let Some(failure) = self.body_failure {
            return Err(failure.into_error());
        }
        Ok(())
    }

    /// Get [`FormData`] reference from request with the default size limit.
    ///
    /// Parses the request body as form data (either `application/x-www-form-urlencoded`
    /// or `multipart/form-data`) and caches the result for subsequent calls.
    ///
    /// Uses the default size limit from [`secure_max_size()`](Request::secure_max_size) (64KB by
    /// default). For a custom size limit, use
    /// [`form_data_max_size()`](Request::form_data_max_size).
    ///
    /// # Body Handling
    ///
    /// This method intelligently handles body consumption:
    ///
    /// - URL-encoded forms retain raw bytes in the payload cache.
    /// - Multipart forms read directly from the body stream unless payload bytes were cached first.
    /// - If the body was already consumed by [`payload()`](Request::payload), it reuses the cached
    ///   payload bytes to parse the form data.
    /// - The parsed [`FormData`] is cached, so subsequent calls return the cached result.
    ///
    /// This allows middleware to read the raw body via `payload()` while still allowing
    /// handlers to access parsed form data.
    ///
    /// # Content Type Requirements
    ///
    /// Returns [`ParseError::NotFormData`] if the `Content-Type` header is not:
    /// - `application/x-www-form-urlencoded`
    /// - `multipart/form-data`
    ///
    /// # Note
    ///
    /// For multipart form data, file uploads are written to temporary files but the
    /// overall request size is still subject to the secure max size limit.
    /// Multipart forms also allow at most 128 parts, 32 files, and 32 raw headers
    /// per part by default; configure these counts with [`Request::set_form_limits`]
    /// or [`FormLimits`]. Exceeding any configured count returns
    /// [`ParseError::PayloadTooLarge`] (HTTP 413).
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Access form fields
    /// let form_data = req.form_data().await?;
    /// let username = form_data.fields.get("username");
    ///
    /// // Access uploaded files
    /// let file = form_data.files.get("avatar");
    /// ```
    #[inline]
    pub async fn form_data(&mut self) -> ParseResult<&FormData> {
        self.form_data_max_size(self.secure_max_size()).await
    }

    /// Get [`FormData`] reference from request with a custom size limit.
    ///
    /// Similar to [`form_data()`](Request::form_data), but allows specifying a custom
    /// maximum size limit instead of using the default.
    ///
    /// # Arguments
    ///
    /// * `max_size` - Maximum allowed body size in bytes. If the body exceeds this limit, an error
    ///   is returned.
    ///
    /// # Caching Behavior
    ///
    /// Cached forms are checked against the current byte and multipart count limits.
    /// A stricter lookup leaves the cached data intact for callers with larger limits.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Allow up to 1MB form data
    /// let form_data = req.form_data_max_size(1024 * 1024).await?;
    /// let username = form_data.fields.get("username");
    /// ```
    #[inline]
    pub async fn form_data_max_size(&mut self, max_size: usize) -> ParseResult<&FormData> {
        let limits = self.form_limits;
        if let Some(form) = self.form_data.get() {
            if form.input_bytes > max_size
                || form.parts > limits.max_parts
                || form.file_parts > limits.max_files
                || form.max_part_headers > limits.max_part_headers
                || form.urlencoded_fields > limits.max_urlencoded_fields
            {
                return Err(ParseError::PayloadTooLarge);
            }
        } else {
            let ctype = self
                .content_type()
                .filter(is_form_content_type)
                .ok_or(ParseError::NotFormData)?;
            if ctype.subtype() == mime::WWW_FORM_URLENCODED {
                let form = FormData::from_urlencoded(
                    self.payload_with_max_size(max_size).await?,
                    limits.max_urlencoded_fields,
                )?;
                return self.cache_form_result(Ok(form), true);
            }
            #[cfg(not(feature = "multipart"))]
            return Err(ParseError::InvalidContentType);
            #[cfg(feature = "multipart")]
            {
                if self.body.is_none() {
                    let bytes = self.payload_with_max_size(max_size).await?.clone();
                    self.body_failure = Some(BodyReadFailure::Consumed);
                    let result = FormData::read(
                        self.headers(),
                        ReqBody::Once(bytes).into_data_stream(),
                        limits,
                    )
                    .await;
                    return self.cache_form_result(result, true);
                }
                self.ensure_body_available()?;
                if hyper::body::Body::size_hint(&self.body).lower() > max_size as u64 {
                    self.body = ReqBody::None;
                    self.body_failure = Some(BodyReadFailure::TooLarge);
                    return Err(ParseError::PayloadTooLarge);
                }
                self.body_failure = Some(BodyReadFailure::Consumed);
                let body = std::mem::replace(&mut self.body, ReqBody::None);
                let limited = Limited::new(body, max_size);
                let result =
                    FormData::read(self.headers(), limited.into_data_stream(), limits).await;
                return self.cache_form_result(result, false);
            }
        }
        Ok(self
            .form_data
            .get()
            .expect("form data cache should be initialized"))
    }

    fn cache_form_result(
        &mut self,
        result: ParseResult<FormData>,
        retained: bool,
    ) -> ParseResult<&FormData> {
        match result {
            Ok(form_data) => {
                let _ = self.form_data.set(form_data);
                if retained {
                    self.body_failure = None;
                }
                Ok(self
                    .form_data
                    .get()
                    .expect("form data cache should be initialized"))
            }
            Err(error) => {
                self.body_failure = Some(BodyReadFailure::of(&error));
                Err(error)
            }
        }
    }

    /// Extract request as type `T` from request's different parts.
    #[inline]
    pub async fn extract<'de, T>(&'de mut self, depot: &'de mut Depot) -> ParseResult<T>
    where
        T: Extractible<'de> + Deserialize<'de> + Send,
    {
        self.extract_with_metadata(depot, T::metadata()).await
    }

    /// Extract request as type `T` from request's different parts.
    #[inline]
    pub async fn extract_with_metadata<'de, T>(
        &'de mut self,
        depot: &'de mut Depot,
        metadata: &'de Metadata,
    ) -> ParseResult<T>
    where
        T: Deserialize<'de> + Send,
    {
        from_request(self, depot, metadata).await
    }

    /// Parse url params as type `T` from request.
    #[inline]
    pub fn parse_params<'de, T>(&'de mut self) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        let params = self.params().iter();
        from_str_map(params).map_err(ParseError::Deserialize)
    }

    /// Parse queries as type `T` from request.
    #[inline]
    pub fn parse_queries<'de, T>(&'de mut self) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        let queries = self.try_queries()?.iter_all();
        from_str_multi_map(queries).map_err(ParseError::Deserialize)
    }

    /// Parse headers as type `T` from request.
    ///
    /// Repeated values are grouped by header name. Sequence fields receive all
    /// values in their stored order; scalar fields use the first value, as with
    /// [`Request::header`]. Values are not split on commas.
    #[inline]
    pub fn parse_headers<'de, T>(&'de mut self) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        let headers = self.headers();
        let iter = headers.keys().map(|name| {
            (
                name.as_str(),
                headers
                    .get_all(name)
                    .iter()
                    .map(|value| value.to_str().unwrap_or_default()),
            )
        });
        from_str_multi_map(iter).map_err(ParseError::Deserialize)
    }

    cfg_feature! {
        #![feature = "cookie"]
        /// Parse cookies as type `T` from request.
        #[inline]
        pub fn parse_cookies<'de, T>(&'de mut self) -> ParseResult<T>
        where
            T: Deserialize<'de>,
        {
            let iter = self
                .cookies()
                .iter()
                .map(|c| c.name_value());
            from_str_map(iter).map_err(ParseError::Deserialize)
        }
    }

    /// Parses the JSON request body into type `T`.
    ///
    /// Uses the default size limit from [`secure_max_size()`](Request::secure_max_size).
    ///
    /// # Content Type
    ///
    /// Requires `Content-Type: application/json`. Returns [`ParseError::InvalidContentType`]
    /// if the content type doesn't match.
    ///
    /// # Empty Body Handling
    ///
    /// An empty body is treated as JSON `null`, allowing deserialization into `Option<T>`.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// #[derive(Deserialize)]
    /// struct CreateUser {
    ///     name: String,
    ///     email: String,
    /// }
    ///
    /// let user: CreateUser = req.parse_json().await?;
    /// ```
    #[inline]
    pub async fn parse_json<'de, T>(&'de mut self) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        self.parse_json_with_max_size(self.secure_max_size()).await
    }

    /// Parses the JSON request body into type `T` with a custom size limit.
    ///
    /// See [`parse_json()`](Request::parse_json) for details.
    #[inline]
    pub async fn parse_json_with_max_size<'de, T>(&'de mut self, max_size: usize) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        if let Some(ctype) = self.content_type()
            && is_json_content_type(&ctype)
        {
            self.payload_with_max_size(max_size)
                .await
                .and_then(|payload| {
                    // fix issue https://github.com/salvo-rs/salvo/issues/545
                    let payload = if payload.is_empty() {
                        "null".as_bytes()
                    } else {
                        payload.as_ref()
                    };
                    crate::serde::from_json_slice_with_path::<T>(payload)
                        .map_err(ParseError::SerdeJson)
                })
        } else {
            Err(ParseError::InvalidContentType)
        }
    }

    /// Parses the form request body into type `T`.
    ///
    /// Deserializes form fields into the target type. Works with both
    /// `application/x-www-form-urlencoded` and `multipart/form-data` content types.
    ///
    /// # Content Type
    ///
    /// Requires `Content-Type` to be either `application/x-www-form-urlencoded`
    /// or `multipart/form-data`. Returns [`ParseError::InvalidContentType`] otherwise.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// #[derive(Deserialize)]
    /// struct LoginForm {
    ///     username: String,
    ///     password: String,
    /// }
    ///
    /// let form: LoginForm = req.parse_form().await?;
    /// ```
    #[inline]
    pub async fn parse_form<'de, T>(&'de mut self) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        if let Some(ctype) = self.content_type()
            && is_form_content_type(&ctype)
        {
            from_str_multi_map(self.form_data().await?.fields.iter_all())
                .map_err(ParseError::Deserialize)
        } else {
            Err(ParseError::InvalidContentType)
        }
    }

    /// Parses the request body as either JSON or form data into type `T`.
    ///
    /// Automatically detects the content type and parses accordingly:
    /// - `application/json` → parses as JSON
    /// - `application/x-www-form-urlencoded` or `multipart/form-data` → parses as form
    ///
    /// Uses the default size limit from [`secure_max_size()`](Request::secure_max_size).
    ///
    /// # Use Case
    ///
    /// Useful for APIs that accept both JSON and form submissions for the same endpoint.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // Works with both JSON and form submissions
    /// let data: MyStruct = req.parse_body().await?;
    /// ```
    #[inline]
    pub async fn parse_body<'de, T>(&'de mut self) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        self.parse_body_with_max_size(self.secure_max_size()).await
    }

    /// Parses the request body as either JSON or form data with a custom size limit.
    ///
    /// See [`parse_body()`](Request::parse_body) for details.
    pub async fn parse_body_with_max_size<'de, T>(&'de mut self, max_size: usize) -> ParseResult<T>
    where
        T: Deserialize<'de>,
    {
        if let Some(ctype) = self.content_type() {
            if is_form_content_type(&ctype) {
                return from_str_multi_map(
                    self.form_data_max_size(max_size).await?.fields.iter_all(),
                )
                .map_err(ParseError::Deserialize);
            } else if is_json_content_type(&ctype) {
                return self.payload_with_max_size(max_size).await.and_then(|body| {
                    crate::serde::from_json_slice_with_path::<T>(body)
                        .map_err(ParseError::SerdeJson)
                });
            }
        }
        Err(ParseError::InvalidContentType)
    }
}

#[derive(Clone, Copy, Debug)]
enum BodyReadFailure {
    Consumed,
    TooLarge,
    Other,
}

impl BodyReadFailure {
    fn of(error: &ParseError) -> Self {
        match error {
            ParseError::PayloadTooLarge => Self::TooLarge,
            _ => Self::Other,
        }
    }

    fn into_error(self) -> ParseError {
        match self {
            Self::Consumed => ParseError::other("request body has already been consumed"),
            Self::TooLarge => ParseError::PayloadTooLarge,
            Self::Other => ParseError::other("request body could not be read"),
        }
    }
}

/// Whether a content type denotes form data this request can parse, i.e.
/// `application/x-www-form-urlencoded` or any `multipart/*` (the underlying
/// [`FormData`] reader keys off the multipart boundary). Keeping the predicate in
/// one place ensures `form_data*`, `parse_form` and `parse_body*` agree on what is
/// accepted instead of diverging on exotic `multipart/*` subtypes.
pub(crate) fn is_json_content_type(ctype: &Mime) -> bool {
    ctype.type_() == mime::APPLICATION
        && (ctype.subtype() == mime::JSON || ctype.suffix() == Some(mime::JSON))
}

pub(crate) fn is_form_content_type(ctype: &Mime) -> bool {
    ctype.subtype() == mime::WWW_FORM_URLENCODED || ctype.type_() == mime::MULTIPART
}

// Match the dispatch and boundary parsing in FormData::read. URL-encoded
// parsing ignores all Content-Type parameters, including charset. Multipart
// parsing uses the decoded, case-sensitive boundary; MIME spelling, quoting
// and unrelated parameters do not affect the already-parsed fields/files.
fn same_form_content_type(left: &HeaderMap, right: &HeaderMap) -> bool {
    fn parse(headers: &HeaderMap) -> Option<(&str, Mime)> {
        let value = headers.get(CONTENT_TYPE)?.to_str().ok()?;
        let mime = value.parse::<Mime>().ok()?;
        Some((value, mime))
    }
    #[cfg_attr(not(feature = "multipart"), allow(unused_variables))]
    let (Some((left_value, left_mime)), Some((right_value, right_mime))) =
        (parse(left), parse(right))
    else {
        return false;
    };
    if left_mime.subtype() == mime::WWW_FORM_URLENCODED {
        return right_mime.subtype() == mime::WWW_FORM_URLENCODED;
    }
    if right_mime.subtype() == mime::WWW_FORM_URLENCODED {
        return false;
    }
    #[cfg(feature = "multipart")]
    if left_mime.type_() == mime::MULTIPART && right_mime.type_() == mime::MULTIPART {
        return multra::parse_boundary(left_value)
            .ok()
            .zip(multra::parse_boundary(right_value).ok())
            .is_some_and(|(left, right)| left == right);
    }
    false
}

fn is_length_limit_error(error: &(dyn StdError + 'static)) -> bool {
    if error.is::<http_body_util::LengthLimitError>() {
        return true;
    }
    if let Some(error) = error.downcast_ref::<std::io::Error>()
        && let Some(inner) = error.get_ref()
        && is_length_limit_error(inner)
    {
        return true;
    }
    let mut source = error.source();
    while let Some(error) = source {
        if error.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        source = error.source();
    }
    false
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "fix-http1-request-uri")]
    #[test]
    fn only_server_uri_fix_uses_the_original_host_and_scheme() {
        let incoming = || {
            hyper::Request::builder()
                .uri("/path")
                .header(http::header::HOST, "original.example")
                .body(ReqBody::None)
                .unwrap()
        };

        let direct = Request::from_hyper(incoming(), Scheme::HTTPS);
        assert_eq!(direct.uri(), "/path");

        let mut served = Request::from_hyper(incoming(), Scheme::HTTPS);
        served.defer_http1_uri_fix();
        served.headers_mut().insert(
            http::header::HOST,
            HeaderValue::from_static("rewritten.example"),
        );
        assert_eq!(served.uri(), "https://original.example/path");

        let mut served = Request::from_hyper(incoming(), Scheme::HTTPS);
        served.defer_http1_uri_fix();
        *served.scheme_mut() = Scheme::HTTP;
        assert_eq!(served.uri(), "https://original.example/path");
    }

    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::test::TestClient;

    #[cfg(feature = "cookie")]
    #[test]
    fn cookie_names_are_exact_wire_identifiers_and_values_still_decode() {
        let request = TestClient::get("https://example.com/")
            .add_header("cookie", "__Host-session=victim; __%48ost-session=other; name%20with%20spaces=value%20with%20spaces; raw%FF=name; quoted=%22value%22", true)
            .build();
        assert_eq!(request.cookie("__Host-session").unwrap().value(), "victim");
        assert_eq!(request.cookie("__%48ost-session").unwrap().value(), "other");
        assert!(request.cookie("name with spaces").is_none());
        assert_eq!(
            request.cookie("name%20with%20spaces").unwrap().value(),
            "value with spaces"
        );
        assert_eq!(request.cookie("raw%FF").unwrap().value(), "name");
        assert_eq!(request.cookie("quoted").unwrap().value(), "\"value\"");
    }

    #[cfg(feature = "cookie")]
    #[test]
    fn rebuilding_cookies_preserves_encoded_names_across_header_lines() {
        let mut request = TestClient::get("https://example.com/")
            .add_header("cookie", "__Host-session=victim", true)
            .build();
        let mut hyper = request.strip_to_hyper::<ReqBody>().unwrap();
        hyper.headers_mut().append(
            http::header::COOKIE,
            "__%48ost-session=other; value=a%2Bb".parse().unwrap(),
        );
        request.merge_hyper(hyper);
        assert_eq!(request.cookie("__Host-session").unwrap().value(), "victim");
        assert_eq!(request.cookie("__%48ost-session").unwrap().value(), "other");
        assert_eq!(request.cookie("value").unwrap().value(), "a+b");
    }

    #[test]
    fn direct_uri_edits_refresh_queries() {
        let mut req = TestClient::get("http://localhost/?key=old").build();
        assert_eq!(req.query::<String>("key").as_deref(), Some("old"));
        *req.uri_mut() = "/?key=new".parse().unwrap();
        assert_eq!(req.query::<String>("key").as_deref(), Some("new"));
        *req.uri_mut() = "/".parse().unwrap();
        assert!(req.query::<String>("key").is_none());
    }

    #[cfg(feature = "cookie")]
    #[test]
    fn direct_header_edits_refresh_only_affected_cookies() {
        let mut req = TestClient::get("http://localhost/")
            .add_header("cookie", "a=old", true)
            .build();
        assert_eq!(req.cookie("a").unwrap().value(), "old");
        req.cookies_mut().add(Cookie::new("local", "edit"));
        req.add_header("x-other", "value", true).unwrap();
        assert_eq!(req.cookie("local").unwrap().value(), "edit");
        req.add_header("cookie", "a=new", true).unwrap();
        assert_eq!(req.cookie("a").unwrap().value(), "new");
        req.add_header("cookie", "b=second", false).unwrap();
        assert_eq!(req.cookie("b").unwrap().value(), "second");
        req.headers_mut().remove("cookie");
        assert!(req.cookies().iter().next().is_none());
    }

    #[tokio::test]
    async fn direct_header_edits_invalidate_forms_when_parsing_changes() {
        let mut req = TestClient::post("http://localhost/")
            .raw_form("k=v")
            .build();
        assert!(req.form_data().await.is_ok());
        req.add_header(
            "content-type",
            "application/x-www-form-urlencoded; charset=utf-8",
            true,
        )
        .unwrap();
        assert!(req.form_data.get().is_some());
        req.headers_mut()
            .insert("content-type", "text/plain".parse().unwrap());
        assert!(matches!(
            req.form_data().await,
            Err(ParseError::NotFormData)
        ));
        req.add_header("content-type", "application/x-www-form-urlencoded", true)
            .unwrap();
        assert_eq!(req.form_data().await.unwrap().fields.get("k").unwrap(), "v");
    }

    #[cfg(feature = "cookie")]
    #[test]
    fn cookie_cache_tracks_all_header_lines_and_preserves_unrelated_jar_edits() {
        let mut req = Request::new();
        assert!(req.cookies().iter().next().is_none());
        req.add_header("cookie", "original=old", true).unwrap();
        assert_eq!(req.cookie("original").unwrap().value(), "old");
        req.add_header("cookie", "second=added", false).unwrap();
        assert_eq!(req.cookie("second").unwrap().value(), "added");

        req.cookies_mut().remove(Cookie::from("original"));
        req.cookies_mut().add(Cookie::new("second", "edited"));
        req.headers_mut().insert("x-other", "yes".parse().unwrap());
        req.add_header("x-another", "value", true).unwrap();
        assert!(req.cookie("original").is_none());
        assert_eq!(req.cookie("second").unwrap().value(), "edited");
        let response = Response::with_request_cookies(&req);
        assert!(response.cookie("original").is_none());
        assert_eq!(response.cookie("second").unwrap().value(), "edited");

        req.headers_mut()
            .insert("cookie", "new=fresh".parse().unwrap());
        assert!(
            Response::with_request_cookies(&req)
                .cookie("second")
                .is_none()
        );
        assert_eq!(req.cookies_mut().get("new").unwrap().value(), "fresh");
        req.headers_mut().remove("cookie");
        assert!(req.cookies().iter().next().is_none());
    }

    #[cfg(feature = "cookie")]
    #[test]
    fn restoring_a_cookie_header_does_not_resurrect_old_jar_edits() {
        let mut req = Request::new();
        req.add_header("cookie", "name=original", true).unwrap();
        req.cookies_mut().add(Cookie::new("name", "edited"));
        req.headers_mut().remove("cookie");
        req.add_header("cookie", "name=original", true).unwrap();
        assert_eq!(req.cookie("name").unwrap().value(), "original");
    }

    #[cfg(feature = "cookie")]
    #[test]
    fn merge_hyper_refreshes_changed_cookie_headers() {
        let mut req = TestClient::get("http://localhost/")
            .add_header("cookie", "original=old; removed=old", true)
            .build();
        assert_eq!(req.cookie("original").unwrap().value(), "old");
        let mut hyper = req.strip_to_hyper::<ReqBody>().unwrap();
        hyper
            .headers_mut()
            .insert(http::header::COOKIE, "original=new".parse().unwrap());
        hyper
            .headers_mut()
            .append(http::header::COOKIE, "additional=new".parse().unwrap());
        req.merge_hyper(hyper);
        assert_eq!(req.cookie("original").unwrap().value(), "new");
        assert_eq!(req.cookie("additional").unwrap().value(), "new");
        assert!(req.cookie("removed").is_none());
        let mut hyper = req.strip_to_hyper::<ReqBody>().unwrap();
        hyper.headers_mut().remove(http::header::COOKIE);
        req.merge_hyper(hyper);
        assert!(req.cookies().iter().next().is_none());
    }

    #[cfg(feature = "cookie")]
    #[test]
    fn merge_hyper_preserves_cookie_edits_when_headers_are_unchanged() {
        let mut req = TestClient::get("http://localhost/")
            .add_header("cookie", "original=old", true)
            .build();
        req.cookies_mut().add(Cookie::new("original", "middleware"));
        req.cookies_mut().add(Cookie::new("added", "middleware"));
        let hyper = req.strip_to_hyper::<ReqBody>().unwrap();
        req.merge_hyper(hyper);
        assert_eq!(req.cookie("original").unwrap().value(), "middleware");
        assert_eq!(req.cookie("added").unwrap().value(), "middleware");
    }

    #[test]
    #[cfg(feature = "response-observers")]
    fn response_observer_returns_callback_without_service() {
        let mut req = Request::new();
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = called.clone();
        let callback = req.try_on_response(move |_| observed.store(true, Ordering::SeqCst));
        assert!(!called.load(Ordering::SeqCst));
        if let Err(callback) = callback {
            callback(&Response::new());
        } else {
            panic!("standalone request must return the callback");
        }
        assert!(called.load(Ordering::SeqCst));
    }

    #[test]
    #[cfg(feature = "response-observers")]
    fn response_observers_survive_conversion_and_run_once_in_order_despite_panics() {
        let mut req = Request::new();
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Request>();
        let observers = std::sync::Arc::new(ResponseObservers::default());
        req.response_observers = std::sync::Arc::downgrade(&observers);
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        for index in 0..3 {
            let calls = calls.clone();
            assert!(
                req.try_on_response(move |res| {
                    assert_eq!(res.status_code, Some(http::StatusCode::ACCEPTED));
                    calls.lock().unwrap().push(index);
                    if index == 1 {
                        panic!("observer must not break response finalization");
                    }
                })
                .is_ok()
            );
        }
        let hyper = req.strip_to_hyper::<ReqBody>().unwrap();
        req.merge_hyper(hyper);
        let mut res = Response::new();
        res.status_code(http::StatusCode::ACCEPTED);
        let registration = req.response_observers.clone();
        // Tower layers can consume the entire original request on a short circuit.
        drop(req);
        observers.observe(&res);
        observers.observe(&res);
        assert_eq!(*calls.lock().unwrap(), [0, 1, 2]);
        let mut late_request = Request::new();
        late_request.response_observers = registration;
        assert!(late_request.try_on_response(|_| {}).is_err());
    }

    #[tokio::test]
    async fn test_parse_queries() {
        #[derive(Deserialize, Eq, PartialEq, Debug)]
        struct BadMan<'a> {
            name: &'a str,
            age: u8,
            wives: Vec<String>,
            weapons: (u64, String, String),
        }
        #[derive(Deserialize, Eq, PartialEq, Debug)]
        struct GoodMan {
            name: String,
            age: u8,
            wives: String,
            weapons: u64,
        }
        let mut req = TestClient::get(
            "http://127.0.0.1:5801/hello?name=rust&age=25&wives=a&wives=2&weapons=69&weapons=stick&weapons=gun",
        )
        .build();
        let man = req.parse_queries::<BadMan>().unwrap();
        assert_eq!(man.name, "rust");
        assert_eq!(man.age, 25);
        assert_eq!(man.wives, vec!["a", "2"]);
        assert_eq!(man.weapons, (69, "stick".into(), "gun".into()));
        let man = req.parse_queries::<GoodMan>().unwrap();
        assert_eq!(man.name, "rust");
        assert_eq!(man.age, 25);
        assert_eq!(man.wives, "a");
        assert_eq!(man.weapons, 69);
    }

    #[tokio::test]
    async fn test_parse_json() {
        #[derive(Serialize, Deserialize, Eq, PartialEq, Debug)]
        struct User {
            name: String,
        }
        let mut req = TestClient::get("http://127.0.0.1:8698/hello")
            .json(&User {
                name: "jobs".into(),
            })
            .build();
        assert_eq!(
            req.parse_json::<User>().await.unwrap(),
            User {
                name: "jobs".into()
            }
        );
    }
    #[tokio::test]
    async fn test_query() {
        let req = TestClient::get(
            "http://127.0.0.1:5801/hello?name=rust&name=25&name=a&name=2&weapons=98&weapons=gun",
        )
        .build();
        assert_eq!(req.queries().len(), 2);
        assert_eq!(req.query::<String>("name").unwrap(), "rust");
        assert_eq!(req.query::<&str>("name").unwrap(), "rust");
        assert_eq!(req.query::<i64>("weapons").unwrap(), 98);
        let names = req.query::<Vec<&str>>("name").unwrap();
        let weapons = req.query::<(u64, &str)>("weapons").unwrap();
        assert_eq!(names, vec!["rust", "25", "a", "2"]);
        assert_eq!(weapons, (98, "gun"));
    }
    #[tokio::test]
    async fn test_form() {
        let mut req = TestClient::post("http://127.0.0.1:8698/hello?q=rust")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("lover=dog&money=sh*t&q=firefox")
            .build();
        assert_eq!(req.form::<String>("money").await.unwrap(), "sh*t");
        assert_eq!(req.query_or_form::<String>("q").await.unwrap(), "rust");
        assert_eq!(req.form_or_query::<String>("q").await.unwrap(), "firefox");

        #[cfg(feature = "multipart")]
        {
            let mut req: Request = TestClient::post("http://127.0.0.1:8698/hello?q=rust")
                .add_header(
                    "content-type",
                    "multipart/form-data; boundary=----WebKitFormBoundary0mkL0yrNNupCojyz",
                    true,
                )
                .body(
                    "------WebKitFormBoundary0mkL0yrNNupCojyz\r\n\
Content-Disposition: form-data; name=\"money\"\r\n\r\nsh*t\r\n\
------WebKitFormBoundary0mkL0yrNNupCojyz\r\n\
Content-Disposition: form-data; name=\"file1\"; filename=\"err.txt\"\r\n\
Content-Type: text/plain\r\n\r\n\
file content\r\n\
------WebKitFormBoundary0mkL0yrNNupCojyz--\r\n",
                )
                .build();
            assert_eq!(req.form::<String>("money").await.unwrap(), "sh*t");
            let file = req.file("file1").await.unwrap();
            assert_eq!(file.name().unwrap(), "err.txt");
            assert_eq!(file.headers().get("content-type").unwrap(), "text/plain");
            let files = req.files("file1").await.unwrap();
            assert_eq!(files[0].name().unwrap(), "err.txt");

            let mut req: Request = TestClient::post("http://127.0.0.1:8698/hello")
                .add_header(
                    "content-type",
                    "multipart/form-data; boundary=----WebKitFormBoundaryNoPartContentType",
                    true,
                )
                .body(
                    "------WebKitFormBoundaryNoPartContentType\r\n\
Content-Disposition: form-data; name=\"file1\"; filename=\"err.txt\"\r\n\r\n\
file content\r\n\
------WebKitFormBoundaryNoPartContentType--\r\n",
                )
                .build();
            let file = req.file("file1").await.unwrap();
            assert_eq!(file.name().unwrap(), "err.txt");
        }
    }

    #[tokio::test]
    async fn test_form_data_multipart_requires_boundary() {
        let mut req = TestClient::post("http://127.0.0.1:8698/upload")
            .add_header("content-type", "multipart/form-data", true)
            .body("ignored")
            .build();

        let err = req.form_data().await.unwrap_err();
        assert!(matches!(err, ParseError::InvalidContentType));
    }

    /// Test that `form_data()` works correctly after `payload()` has been accessed.
    ///
    /// This simulates a common scenario where middleware reads the request body
    /// via `payload()` before the handler tries to parse form data. The cached
    /// payload bytes should be reused by `form_data()`.
    #[tokio::test]
    async fn test_form_data_after_payload() {
        // Test 1: URL-encoded form (application/x-www-form-urlencoded)
        // Simulates browser submitting a simple HTML form
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("username=test_user&password=secret123")
            .build();

        // Access payload first - simulates middleware reading the body
        let payload = req.payload().await.unwrap();
        assert!(!payload.is_empty());
        assert_eq!(payload.as_ref(), b"username=test_user&password=secret123");

        // form_data() should still work by using cached payload bytes
        let form_data = req.form_data().await.unwrap();
        assert_eq!(form_data.fields.get("username").unwrap(), "test_user");
        assert_eq!(form_data.fields.get("password").unwrap(), "secret123");

        // Verify form_data can be accessed multiple times (caching works)
        let form_data_again = req.form_data().await.unwrap();
        assert_eq!(form_data_again.fields.get("username").unwrap(), "test_user");

        // Test 2: Multipart form (multipart/form-data)
        // Simulates browser submitting a form with file upload
        #[cfg(feature = "multipart")]
        {
            let mut req = TestClient::post("http://127.0.0.1:8698/upload")
                .add_header(
                    "content-type",
                    "multipart/form-data; boundary=----WebKitFormBoundary7MA4YWxkTrZu0gW",
                    true,
                )
                .body(
                    "------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n\
Content-Disposition: form-data; name=\"title\"\r\n\r\nMy Document\r\n\
------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n\
Content-Disposition: form-data; name=\"file\"; filename=\"test.txt\"\r\n\
Content-Type: text/plain\r\n\r\n\
Hello World\r\n\
------WebKitFormBoundary7MA4YWxkTrZu0gW--\r\n",
                )
                .build();

            // Access payload first - simulates middleware or logging reading the body
            let payload = req.payload().await.unwrap();
            assert!(!payload.is_empty());

            // form_data() should still parse multipart data from cached payload
            let form_data = req.form_data().await.unwrap();
            assert_eq!(form_data.fields.get("title").unwrap(), "My Document");

            // Verify file upload data is correctly parsed
            let file = form_data.files.get("file").unwrap();
            assert_eq!(file.name().unwrap(), "test.txt");
            assert_eq!(file.content_type().unwrap(), "text/plain");
        }
    }

    #[tokio::test]
    async fn cached_urlencoded_forms_observe_current_limits() {
        let data = "x=1&x=2&empty=";
        let mut req = TestClient::post("http://localhost/form")
            .raw_form(data)
            .build();
        let form = req.form_data_max_size(data.len()).await.unwrap();
        assert_eq!(form.fields.get_vec("x").unwrap(), &["1", "2"]);
        assert_eq!(form.fields.get("empty").unwrap(), "");
        assert!(matches!(
            req.form_data_max_size(data.len() - 1).await,
            Err(ParseError::PayloadTooLarge)
        ));
        req.set_secure_max_size(1);
        assert!(matches!(
            req.form_data().await,
            Err(ParseError::PayloadTooLarge)
        ));
        assert!(req.form_data_max_size(data.len()).await.is_ok());
    }

    #[cfg(feature = "multipart")]
    #[tokio::test]
    async fn cached_multipart_forms_count_bytes_and_unnamed_parts() {
        let data = "--b\r\nContent-Disposition: form-data\r\n\r\na\r\n--b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a\"\r\n\r\nb\r\n--b--\r\n";
        for keep_payload in [false, true] {
            let mut req = TestClient::post("http://localhost/form")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(data)
                .build();
            if keep_payload {
                req.payload().await.unwrap();
            }
            req.form_data_max_size(data.len()).await.unwrap();
            assert_eq!(req.payload.get().is_some(), keep_payload);
            assert!(matches!(
                req.form_data_max_size(data.len() - 1).await,
                Err(ParseError::PayloadTooLarge)
            ));
            for limits in [
                FormLimits::new().max_parts(1),
                FormLimits::new().max_files(0),
                FormLimits::new().max_part_headers(0),
            ] {
                req.set_form_limits(limits);
                assert!(matches!(
                    req.form_data().await,
                    Err(ParseError::PayloadTooLarge)
                ));
            }
            req.set_form_limits(
                FormLimits::new()
                    .max_parts(2)
                    .max_files(1)
                    .max_part_headers(1),
            );
            assert!(req.form_data().await.is_ok());
            req.limit_body(1);
            assert!(matches!(
                req.form_data().await,
                Err(ParseError::PayloadTooLarge)
            ));
        }
    }

    #[cfg(feature = "multipart")]
    #[tokio::test]
    async fn cached_multipart_forms_enforce_tightened_part_header_limits() {
        use crate::http::StatusCode;
        use crate::{Router, Service, handler};

        // Includes duplicate header names on a named part (4 raw lines) and 3 raw lines on an
        // anonymous part so cached re-validation exercises both duplicate and unnamed counts.
        let body = concat!(
            "--b\r\n",
            "Content-Disposition: form-data\r\n",
            "X-Anon-A: 1\r\n",
            "X-Anon-B: 2\r\n",
            "\r\nanon\r\n",
            "--b\r\n",
            "Content-Disposition: form-data; name=\"item\"\r\n",
            "X-Tag: one\r\n",
            "X-Tag: two\r\n",
            "X-Tag: three\r\n",
            "\r\nvalue\r\n",
            "--b--\r\n",
        );

        for keep_payload in [false, true] {
            let mut req = TestClient::post("http://localhost/form")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(body)
                .build();
            if keep_payload {
                req.payload().await.unwrap();
            }
            let form = req.form_data().await.unwrap();
            assert_eq!(form.max_part_headers, 4);
            assert_eq!(form.fields.get("item").map(String::as_str), Some("value"));

            // Tightening below 4 rejects the cached form; relaxing back to 4 restores access.
            req.set_form_limits(FormLimits::new().max_part_headers(3));
            assert!(matches!(
                req.form_data().await,
                Err(ParseError::PayloadTooLarge)
            ));
            assert!(matches!(
                req.try_form::<String>("item").await,
                Err(ParseError::PayloadTooLarge)
            ));

            req.set_form_limits(FormLimits::new().max_part_headers(4));
            assert_eq!(req.try_form::<String>("item").await.unwrap(), "value");
        }

        // End-to-end Service test: upstream hoop caches FormData under default limits (32),
        // downstream route hoop tightens max_part_headers(3) -> handler receives HTTP 413.
        #[handler]
        async fn pre_parse(req: &mut Request) -> Result<(), ParseError> {
            req.form_data().await?;
            Ok(())
        }

        #[handler]
        async fn read_field(req: &mut Request) -> Result<String, ParseError> {
            req.try_form::<String>("item").await
        }

        let service = Service::new(
            Router::new()
                .hoop(pre_parse)
                .push(
                    Router::with_path("strict")
                        .hoop(FormLimits::new().max_part_headers(3))
                        .post(read_field),
                )
                .push(
                    Router::with_path("exact")
                        .hoop(FormLimits::new().max_part_headers(4))
                        .post(read_field),
                ),
        );

        let strict_res = TestClient::post("http://localhost/strict")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(strict_res.status_code, Some(StatusCode::PAYLOAD_TOO_LARGE));

        let exact_res = TestClient::post("http://localhost/exact")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(exact_res.status_code, Some(StatusCode::OK));
    }

    #[tokio::test]
    async fn url_encoded_form_keeps_the_original_payload() {
        let mut req = TestClient::post("http://localhost/form")
            .raw_form("field=hello%2Bworld&empty=&field=again")
            .build();
        assert_eq!(
            req.form_data().await.unwrap().fields.get("field").unwrap(),
            "hello+world"
        );
        let bytes = req.payload().await.unwrap().clone();
        assert_eq!(bytes, "field=hello%2Bworld&empty=&field=again");
        assert!(
            matches!(req.take_body_for_forwarding().unwrap(), ReqBody::Once(body) if body == bytes)
        );
    }

    #[cfg(feature = "multipart")]
    #[tokio::test]
    async fn parsed_multipart_cannot_create_an_empty_payload_cache() {
        let mut req = TestClient::post("http://localhost/form")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body("--b\r\nContent-Disposition: form-data; name=\"field\"\r\n\r\nvalue\r\n--b--\r\n")
            .build();
        assert_eq!(
            req.form_data().await.unwrap().fields.get("field").unwrap(),
            "value"
        );
        assert!(req.payload().await.is_err());
        assert!(req.payload.get().is_none());
        assert!(req.take_body_for_forwarding().is_err());
        // The parsed form remains available even though its raw bytes are gone.
        assert_eq!(
            req.form_data().await.unwrap().fields.get("field").unwrap(),
            "value"
        );
    }

    async fn assert_consumed_body_cannot_be_retried(req: &mut Request, too_large: bool) {
        let failure = req.payload().await.unwrap_err();
        assert_eq!(matches!(failure, ParseError::PayloadTooLarge), too_large);
        let failure = req.form_data().await.unwrap_err();
        assert_eq!(matches!(failure, ParseError::PayloadTooLarge), too_large);
        assert!(req.take_body().is_none());
        let failure = req.payload().await.unwrap_err();
        assert_eq!(matches!(failure, ParseError::PayloadTooLarge), too_large);
        assert!(req.body_mut().is_none());
        let failure = req.payload().await.unwrap_err();
        assert_eq!(matches!(failure, ParseError::PayloadTooLarge), too_large);
        req.replace_body(ReqBody::None);
        let failure = req.payload().await.unwrap_err();
        assert_eq!(matches!(failure, ParseError::PayloadTooLarge), too_large);
        let stripped = req.strip_to_hyper::<ReqBody>().unwrap();
        req.merge_hyper(stripped);
        let failure = req.payload().await.unwrap_err();
        assert_eq!(matches!(failure, ParseError::PayloadTooLarge), too_large);
        assert!(req.payload.get().is_none());
        assert!(req.take_body_for_forwarding().is_err());
        // Installing bytes through the mutable accessor clears the old failure.
        *req.body_mut() = ReqBody::from("field=replaced");
        req.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        assert_eq!(req.payload().await.unwrap(), "field=replaced");
        assert_eq!(
            req.form_data().await.unwrap().fields.get("field").unwrap(),
            "replaced"
        );
        assert!(req.take_body_for_forwarding().is_ok());
        req.replace_body(ReqBody::from(""));
        assert!(req.payload().await.unwrap().is_empty());
        assert!(req.take_body_for_forwarding().is_ok());
    }

    #[tokio::test]
    async fn failed_body_helpers_cannot_retry_as_empty() {
        for (content_type, body) in [
            ("application/x-www-form-urlencoded", "field=value"),
            #[cfg(feature = "multipart")]
            (
                "multipart/form-data; boundary=b",
                "--b\r\nContent-Disposition: form-data; name=\"field\"\r\n\r\nvalue\r\n--b--\r\n",
            ),
        ] {
            for parse_form in [false, true] {
                let mut req = TestClient::post("http://localhost/form")
                    .add_header("content-type", content_type, true)
                    .body(body)
                    .build();
                if parse_form {
                    assert!(matches!(
                        req.form_data_max_size(2).await,
                        Err(ParseError::PayloadTooLarge)
                    ));
                } else {
                    assert!(matches!(
                        req.payload_with_max_size(2).await,
                        Err(ParseError::PayloadTooLarge)
                    ));
                }
                assert_consumed_body_cannot_be_retried(&mut req, true).await;

                let mut req = TestClient::post("http://localhost/form")
                    .add_header("content-type", content_type, true)
                    .build();
                let stream = futures_util::stream::once(async {
                    Err::<hyper::body::Frame<Bytes>, crate::BoxedError>(
                        std::io::Error::other("request read failed").into(),
                    )
                });
                req.replace_body(ReqBody::Boxed {
                    inner: Box::pin(http_body_util::StreamBody::new(stream)),
                    fuse_config: None,
                });
                if parse_form {
                    assert!(req.form_data().await.is_err());
                } else {
                    assert!(req.payload().await.is_err());
                }
                assert_consumed_body_cannot_be_retried(&mut req, false).await;
            }
        }
    }

    #[tokio::test]
    async fn cancelled_body_helpers_cannot_retry_as_empty() {
        use futures_util::FutureExt;

        for content_type in [
            "application/x-www-form-urlencoded",
            #[cfg(feature = "multipart")]
            "multipart/form-data; boundary=b",
        ] {
            for parse_form in [false, true] {
                let mut req = TestClient::post("http://localhost/form")
                    .add_header("content-type", content_type, true)
                    .build();
                let stream = futures_util::stream::pending::<
                    Result<hyper::body::Frame<Bytes>, crate::BoxedError>,
                >();
                req.replace_body(ReqBody::Boxed {
                    inner: Box::pin(http_body_util::StreamBody::new(stream)),
                    fuse_config: None,
                });
                if parse_form {
                    assert!(req.form_data().now_or_never().is_none());
                } else {
                    assert!(req.payload().now_or_never().is_none());
                }
                assert_consumed_body_cannot_be_retried(&mut req, false).await;
            }
        }
    }

    #[tokio::test]
    async fn cached_empty_payload_remains_forwardable_after_form_parsing() {
        let mut req = TestClient::post("http://localhost/form")
            .raw_form("")
            .build();
        assert!(req.payload().await.unwrap().is_empty());
        assert!(req.form_data().await.unwrap().fields.is_empty());
        assert!(req.payload().await.unwrap().is_empty());
        assert!(
            matches!(req.take_body_for_forwarding().unwrap(), ReqBody::Once(bytes) if bytes.is_empty())
        );
    }

    #[cfg(feature = "multipart")]
    #[tokio::test]
    async fn cached_multipart_limit_failure_survives_cache_invalidation() {
        let mut req = TestClient::post("http://localhost/form")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body("--b\r\nContent-Disposition: form-data; name=\"field\"\r\n\r\nvalue\r\n--b--\r\n")
            .build();
        req.payload().await.unwrap();
        req.set_form_limits(FormLimits::new().max_parts(0));
        assert!(matches!(
            req.form_data().await,
            Err(ParseError::PayloadTooLarge)
        ));
        // The raw bytes are still valid until an accessor deliberately clears
        // their cache; the failed form parse must survive that invalidation.
        assert!(!req.payload().await.unwrap().is_empty());
        req.take_body();
        assert!(matches!(
            req.payload().await,
            Err(ParseError::PayloadTooLarge)
        ));
        req.body_mut();
        assert!(matches!(
            req.form_data().await,
            Err(ParseError::PayloadTooLarge)
        ));
        assert!(req.take_body_for_forwarding().is_err());
    }

    #[tokio::test]
    async fn test_replace_body_refreshes_payload() {
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("username=first")
            .build();

        let payload = req.payload().await.unwrap().clone();
        assert_eq!(payload.as_ref(), b"username=first");

        req.replace_body(ReqBody::from("username=second"));

        let payload = req.payload().await.unwrap();
        assert_eq!(payload.as_ref(), b"username=second");
    }

    #[tokio::test]
    async fn test_replace_body_refreshes_form_data() {
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("username=first")
            .build();

        let form_data = req.form_data().await.unwrap();
        assert_eq!(form_data.fields.get("username").unwrap(), "first");

        req.replace_body(ReqBody::from("username=second"));

        let form_data = req.form_data().await.unwrap();
        assert_eq!(form_data.fields.get("username").unwrap(), "second");
    }

    #[tokio::test]
    async fn test_take_body_clears_cached_payload() {
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("username=first")
            .build();

        let payload = req.payload().await.unwrap().clone();
        assert_eq!(payload.as_ref(), b"username=first");

        let old_body = req.take_body();
        assert!(old_body.is_none());
        assert!(req.payload().await.is_err());
        assert!(req.take_body_for_forwarding().is_err());
    }

    #[tokio::test]
    async fn forwarding_tracks_consumption_without_framing_headers() {
        for cache in [false, true] {
            let mut req = TestClient::post("http://localhost/").body("data").build();
            req.headers_mut().clear();
            if cache {
                req.payload().await.unwrap();
            }
            assert!(!req.take_body_for_forwarding().unwrap().is_none());
            assert!(req.take_body_for_forwarding().is_err());
            assert!(req.payload().await.is_err());
            req.replace_body(ReqBody::from(""));
            assert!(req.payload().await.unwrap().is_empty());
            assert!(req.take_body_for_forwarding().is_ok());
        }
    }

    #[test]
    fn discarding_an_adapter_stream_is_not_an_empty_pass_through() {
        let mut req = TestClient::post("http://localhost/").body("data").build();
        let adapter = req.strip_to_hyper::<ReqBody>().unwrap();
        req.merge_hyper(adapter.map(|_| ReqBody::None));
        assert!(req.take_body_for_forwarding().is_err());

        let mut req = Request::new();
        assert!(req.take_body_for_forwarding().unwrap().is_none());
    }

    #[tokio::test]
    async fn test_body_mut_clears_cached_payload() {
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("username=first")
            .build();

        let payload = req.payload().await.unwrap().clone();
        assert_eq!(payload.as_ref(), b"username=first");

        *req.body_mut() = ReqBody::from("username=second");

        let payload = req.payload().await.unwrap();
        assert_eq!(payload.as_ref(), b"username=second");
    }

    #[tokio::test]
    async fn test_form_data_payload_too_large_urlencoded() {
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("username=test_user&password=secret123")
            .build();
        req.set_secure_max_size(10);
        let err = req.form_data().await.unwrap_err();
        assert!(matches!(err, ParseError::PayloadTooLarge));
    }

    #[cfg(feature = "multipart")]
    #[tokio::test]
    async fn test_form_data_payload_too_large_multipart() {
        let mut req = TestClient::post("http://127.0.0.1:8698/upload")
            .add_header(
                "content-type",
                "multipart/form-data; boundary=----WebKitFormBoundary7MA4YWxkTrZu0gW",
                true,
            )
            .body(
                "------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n\
Content-Disposition: form-data; name=\"title\"\r\n\r\nMy Document\r\n\
------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n\
Content-Disposition: form-data; name=\"file\"; filename=\"test.txt\"\r\n\
Content-Type: text/plain\r\n\r\n\
Hello World\r\n\
------WebKitFormBoundary7MA4YWxkTrZu0gW--\r\n",
            )
            .build();
        req.set_secure_max_size(16);
        let err = req.form_data().await.unwrap_err();
        assert!(matches!(err, ParseError::PayloadTooLarge));

        let mut req = TestClient::post("http://127.0.0.1:8698/upload")
            .add_header(
                "content-type",
                "multipart/form-data; boundary=----WebKitFormBoundary7MA4YWxkTrZu0gW",
                true,
            )
            .body(
                "------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n\
Content-Disposition: form-data; name=\"title\"\r\n\r\nMy Document\r\n\
------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n\
Content-Disposition: form-data; name=\"file\"; filename=\"test.txt\"\r\n\
Content-Type: text/plain\r\n\r\n\
Hello World\r\n\
------WebKitFormBoundary7MA4YWxkTrZu0gW--\r\n",
            )
            .build();
        req.set_secure_max_size(1600);
        assert!(req.form_data().await.is_ok());
    }

    #[tokio::test]
    async fn test_form_data_content_length_too_large() {
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .add_header("content-length", "9999", true)
            .raw_form("username=test_user&password=secret123")
            .build();
        req.set_secure_max_size(10);
        let err = req.form_data().await.unwrap_err();
        assert!(matches!(err, ParseError::PayloadTooLarge));
    }

    #[tokio::test]
    async fn test_parse_body_with_max_size_form() {
        #[derive(Deserialize, Eq, PartialEq, Debug)]
        struct LoginForm {
            username: String,
            password: String,
        }
        // Test that small max_size triggers error
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("username=test_user&password=secret123")
            .build();
        let err = req
            .parse_body_with_max_size::<LoginForm>(10)
            .await
            .unwrap_err();
        assert!(matches!(err, ParseError::PayloadTooLarge));

        // Test that sufficient max_size succeeds (need new request since body was consumed)
        let mut req = TestClient::post("http://127.0.0.1:8698/form")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .raw_form("username=test_user&password=secret123")
            .build();
        assert!(
            req.parse_body_with_max_size::<LoginForm>(1000)
                .await
                .is_ok()
        );
    }

    #[test]
    fn test_request_normalized_path() {
        let req = TestClient::get("http://127.0.0.1:8698/public/%2e%2e/admin/users/").build();
        assert_eq!(req.normalized_path().as_deref(), Some("/admin/users"));

        let canonical = TestClient::get("http://127.0.0.1:8698/api/items").build();
        assert!(matches!(
            canonical.normalized_path(),
            Some(std::borrow::Cow::Borrowed("/api/items"))
        ));
    }

    #[tokio::test]
    async fn cached_payload_respects_stricter_downstream_limits() {
        let mut req = TestClient::post("http://127.0.0.1:8698/json")
            .add_header("content-type", "application/json", true)
            .body(r#"{"message":"oversized cached payload"}"#)
            .build();

        assert_eq!(req.payload().await.unwrap().len(), 38);
        assert!(matches!(
            req.payload_with_max_size(16).await,
            Err(ParseError::PayloadTooLarge)
        ));
        // Larger callers still observe the intact cached payload until limit_body revokes it.
        assert_eq!(req.payload_with_max_size(64).await.unwrap().len(), 38);

        req.limit_body(16);
        assert!(matches!(
            req.payload().await,
            Err(ParseError::PayloadTooLarge)
        ));
        assert!(req.take_body_for_forwarding().is_err());
    }

    #[cfg(feature = "cookie")]
    #[test]
    fn duplicate_cookie_names_preserve_first_occurrence() {
        // Deterministic First-Wins `CookieJar` policy (RFC 6265 §5.4 order; note
        // RFC 6265 §4.2.2 advises `__Host-` or distinct names for security isolation).
        let req = TestClient::get("https://app.example.com/admin")
            .add_header(
                "cookie",
                "token=valid_specific; other=1; token=injected_parent",
                true,
            )
            .add_header("cookie", "token=trailing_header; extra=2", false)
            .build();

        assert_eq!(req.cookie("token").unwrap().value(), "valid_specific");
        assert_eq!(req.cookie("other").unwrap().value(), "1");
        assert_eq!(req.cookie("extra").unwrap().value(), "2");

        let res = Response::with_request_cookies(
            &TestClient::get("https://app.example.com/admin")
                .add_header(
                    "cookie",
                    "token=valid_specific; token=injected_parent",
                    true,
                )
                .build(),
        );
        assert_eq!(res.cookie("token").unwrap().value(), "valid_specific");
    }

    #[cfg(feature = "fix-http1-request-uri")]
    #[test]
    fn lazy_http1_uri_fix_rejects_overflowing_or_empty_colon_ports() {
        for valid_host in ["example.com", "example.com:65535", "[::1]:8080"] {
            let hyper_req = hyper::Request::builder()
                .uri("/items")
                .header(http::header::HOST, valid_host)
                .body(ReqBody::None)
                .unwrap();
            let mut req = Request::from_hyper(hyper_req, Scheme::HTTP);
            req.defer_http1_uri_fix();
            assert_eq!(req.uri(), format!("http://{valid_host}/items").as_str());
        }

        for invalid_host in [
            "example.com:65536",
            "example.com:99999",
            "example.com:00000099999",
            "example.com:",
            "example.com:+80",
            "[::1]:65536",
            "[::1]:",
            "user@example.com",
        ] {
            let hyper_req = hyper::Request::builder()
                .uri("/items")
                .header(http::header::HOST, invalid_host)
                .body(ReqBody::None)
                .unwrap();
            let mut req = Request::from_hyper(hyper_req, Scheme::HTTP);
            req.defer_http1_uri_fix();
            assert_eq!(req.uri(), "/items", "invalid host={invalid_host}");
        }
    }

    #[tokio::test]
    async fn oversized_body_size_hint_fails_immediately_without_polling() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        use hyper::body::{Body, Frame, SizeHint};

        struct UnpolledOversizedBody {
            announced: u64,
        }

        impl Body for UnpolledOversizedBody {
            type Data = Bytes;
            type Error = crate::BoxedError;

            fn poll_frame(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
                panic!("oversized body with known size_hint().lower() must not be polled");
            }

            fn size_hint(&self) -> SizeHint {
                SizeHint::with_exact(self.announced)
            }
        }

        for content_type in [
            "application/x-www-form-urlencoded",
            #[cfg(feature = "multipart")]
            "multipart/form-data; boundary=b",
        ] {
            for parse_form in [false, true] {
                let mut req = TestClient::post("http://localhost/upload")
                    .add_header("content-type", content_type, true)
                    .build();
                req.replace_body(ReqBody::Boxed {
                    inner: Box::pin(UnpolledOversizedBody { announced: 1025 }),
                    fuse_config: None,
                });
                let err = if parse_form {
                    req.form_data_max_size(1024).await.unwrap_err()
                } else {
                    req.payload_with_max_size(1024).await.unwrap_err()
                };
                assert!(matches!(err, ParseError::PayloadTooLarge));
                assert_consumed_body_cannot_be_retried(&mut req, true).await;
            }
        }
    }

    #[tokio::test]
    #[cfg(all(feature = "server", feature = "http1", feature = "multipart"))]
    async fn http1_oversized_content_length_rejects_multipart_before_reading_stream_or_tempdir() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::conn::Acceptor;
        use crate::prelude::*;

        #[handler]
        async fn upload(req: &mut Request) -> Result<&'static str, ParseError> {
            req.form_data_max_size(128).await?;
            Ok("uploaded")
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let task = tokio::spawn(server.try_serve(Router::with_path("upload").post(upload)));

        // Declare Content-Length: 1048576 (> 128) and write only the first file part prefix,
        // keeping the socket open without finishing the body. Without fast-fail, `form_data`
        // would create a TempDir and block waiting for more body bytes.
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"POST /upload HTTP/1.1\r\n\
Host: localhost\r\n\
Content-Type: multipart/form-data; boundary=b\r\n\
Content-Length: 1048576\r\n\
\r\n\
--b\r\n\
Content-Disposition: form-data; name=\"f\"; filename=\"huge.bin\"\r\n\r\n\
partial",
            )
            .await
            .unwrap();

        let mut buf = [0u8; 512];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buf))
            .await
            .expect("oversized Content-Length should fail immediately without waiting for body")
            .unwrap();
        let response = String::from_utf8_lossy(&buf[..n]);
        assert!(
            response.starts_with("HTTP/1.1 413 "),
            "expected 413 Payload Too Large, got: {response}"
        );

        task.abort();
        let _ = task.await;
    }
}
