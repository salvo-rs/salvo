use std::fmt::{self, Debug, Formatter};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};

use headers::{Allow, HeaderMapExt, HeaderValue};
use http::header::{ALT_SVC, CONTENT_TYPE};
use http::uri::Scheme;
use hyper::service::Service as HyperService;
use hyper::{Method, Request as HyperRequest, Response as HyperResponse};

use crate::catcher::{Catcher, write_error_default};
use crate::conn::SocketAddr;
use crate::fuse::FuseConfig;
use crate::handler::{Handler, WhenHoop};
use crate::http::body::{ReqBody, ResBody};
#[cfg(feature = "matched-path")]
use crate::http::request::MatchedPath;
use crate::http::{Mime, Request, Response, StatusCode, StatusError};
use crate::routing::{
    CompiledServiceMatch, FlowCtrl, PartialRouter, PathParams, PathState, Router,
    RouterCompilation, RoutingPlan,
};
use crate::{ConnCtrl, Depot};

/// Service http request.
///
/// Automatic 405 responses include methods discoverable through built-in
/// filters and their `and`/`or` combinations. Function filters, callback
/// combinators and custom character checkers are opaque and are not replayed
/// to discover methods. When no method can be inferred, failed routing returns
/// 404. Applications using opaque filters can set their own 405 status and
/// `Allow` header through service middleware.
#[non_exhaustive]
pub struct Service {
    /// The router of this service.
    router: Arc<Router>,
    /// The catcher of this service.
    catcher: Option<Arc<Catcher>>,
    /// These hoops will always be called when request received.
    hoops: Vec<Arc<dyn Handler>>,
    /// The allowed media types of this service.
    allowed_media_types: Arc<Vec<Mime>>,
    reject_dot_segments: bool,
    reject_encoded_backslashes: bool,
    enforce_sni_host_match: bool,
    require_tls_sni: bool,
    max_query_fields: usize,
    compiled_state: OnceLock<Arc<HyperHandlerState>>,
}

impl Debug for Service {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Service")
            .field("router", &self.router)
            .field("catcher", &self.catcher)
            .field("hoops", &self.hoops.len())
            .field("allowed_media_types", &self.allowed_media_types.len())
            .field("reject_dot_segments", &self.reject_dot_segments)
            .field(
                "reject_encoded_backslashes",
                &self.reject_encoded_backslashes,
            )
            .field("enforce_sni_host_match", &self.enforce_sni_host_match)
            .field("require_tls_sni", &self.require_tls_sni)
            .field("max_query_fields", &self.max_query_fields)
            .finish()
    }
}

impl Service {
    /// Create a new Service with a [`Router`].
    ///
    /// Strict ingress validation is enabled by default (`reject_dot_segments(true)`,
    /// `reject_encoded_backslashes(true)`, and `enforce_sni_host_match(true)`). Individual
    /// checks can be relaxed explicitly or disabled together via [`Self::permissive`].
    #[inline]
    pub fn new<T>(router: T) -> Self
    where
        T: Into<Arc<Router>>,
    {
        Self {
            router: router.into(),
            catcher: None,
            hoops: vec![],
            allowed_media_types: Arc::new(vec![]),
            reject_dot_segments: true,
            reject_encoded_backslashes: true,
            enforce_sni_host_match: true,
            require_tls_sni: false,
            max_query_fields: crate::http::request::DEFAULT_MAX_QUERY_FIELDS,
            compiled_state: OnceLock::new(),
        }
    }

    /// Get router in this `Service`.
    #[inline]
    #[must_use]
    pub fn router(&self) -> Arc<Router> {
        self.router.clone()
    }

    /// Returns the configured [`Catcher`], if any.
    #[inline]
    #[must_use]
    pub fn catcher_ref(&self) -> Option<&Arc<Catcher>> {
        self.catcher.as_ref()
    }

    /// Returns the service-level middleware handlers.
    #[inline]
    #[must_use]
    pub fn hoops(&self) -> &[Arc<dyn Handler>] {
        &self.hoops
    }

    /// Returns the allowed response media types.
    #[inline]
    #[must_use]
    pub fn allowed_media_types_ref(&self) -> &Arc<Vec<Mime>> {
        &self.allowed_media_types
    }

    /// When the response code is 400-599 and the body is empty, capture and set the error page
    /// content. If no catcher is set, the default error page will be used.
    ///
    /// # Example
    ///
    /// ```
    /// use salvo_core::catcher::Catcher;
    /// use salvo_core::prelude::*;
    ///
    /// #[handler]
    /// async fn handle404(
    ///     &self,
    ///     _req: &Request,
    ///     _depot: &Depot,
    ///     res: &mut Response,
    ///     ctrl: &mut FlowCtrl,
    /// ) {
    ///     if let Some(StatusCode::NOT_FOUND) = res.status_code {
    ///         res.render("Custom 404 Error Page");
    ///         ctrl.skip_rest();
    ///     }
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     Service::new(Router::new()).catcher(Catcher::default().hoop(handle404));
    /// }
    /// ```
    #[inline]
    #[must_use]
    pub fn catcher(mut self, catcher: impl Into<Arc<Catcher>>) -> Self {
        self.compiled_state = OnceLock::new();
        self.catcher = Some(catcher.into());
        self
    }

    /// Add a handler as middleware, it will run the handler when request received.
    #[inline]
    #[must_use]
    pub fn hoop<H: Handler>(mut self, hoop: H) -> Self {
        self.compiled_state = OnceLock::new();
        self.hoops.push(Arc::new(hoop));
        self
    }

    /// Add a handler as middleware. It runs the handler when a request is received,
    /// but only when the filter returns `true`.
    #[inline]
    #[must_use]
    pub fn hoop_when<H, F>(mut self, hoop: H, filter: F) -> Self
    where
        H: Handler,
        F: Fn(&Request, &Depot) -> bool + Send + Sync + 'static,
    {
        self.compiled_state = OnceLock::new();
        self.hoops.push(Arc::new(WhenHoop {
            inner: hoop,
            filter,
        }));
        self
    }

    /// Sets allowed media types list and returns `Self` for write code chained.
    ///
    /// A response with a disallowed Content-Type is replaced with a 415 error
    /// and processed by the configured catcher. HEAD responses remain bodyless.
    ///
    /// # Example
    ///
    /// ```
    /// # use salvo_core::prelude::*;
    ///
    /// # #[tokio::main]
    /// # async fn main() {
    /// let service = Service::new(Router::new()).allowed_media_types(vec![mime::TEXT_PLAIN]);
    /// # }
    /// ```
    #[inline]
    #[must_use]
    pub fn allowed_media_types<T>(mut self, allowed_media_types: T) -> Self
    where
        T: Into<Arc<Vec<Mime>>>,
    {
        self.compiled_state = OnceLock::new();
        self.allowed_media_types = allowed_media_types.into();
        self
    }

    /// Rejects requests whose URI path contains raw or percent-encoded `.` or `..`
    /// dot-segments with `400 Bad Request` before route matching.
    ///
    /// Enabled (`true`) by default to prevent `/public/%2e%2e/admin` path-confusion bypasses
    /// behind reverse proxies that evaluate path ACLs on the unnormalized request URI. Set to
    /// `false` if your application explicitly relies on RFC 3986 dot-segment folding.
    #[inline]
    #[must_use]
    pub fn reject_dot_segments(mut self, reject: bool) -> Self {
        self.compiled_state = OnceLock::new();
        self.reject_dot_segments = reject;
        self
    }

    /// Rejects requests whose URI path contains percent-encoded backslashes (`%5c` / `%5C`)
    /// with `400 Bad Request` before route matching.
    ///
    /// Enabled (`true`) by default (raw `\` bytes are always rejected) so downstream route
    /// handlers that pass extracted path parameters into Windows filesystem APIs cannot treat
    /// decoded `\` bytes as path separators. Set to `false` only when paths legitimately encode
    /// literal backslash characters in non-filesystem identifiers.
    #[inline]
    #[must_use]
    pub fn reject_encoded_backslashes(mut self, reject: bool) -> Self {
        self.compiled_state = OnceLock::new();
        self.reject_encoded_backslashes = reject;
        self
    }

    /// Rejects TLS requests whose HTTP `Host` / `:authority` does not match the negotiated
    /// TLS SNI `server_name` with `421 Misdirected Request` (RFC 9110 §15.5.20).
    ///
    /// Enabled (`true`) by default on TLS connections to prevent HTTP/2 connection coalescing
    /// and domain fronting across hostnames. Set to `false` behind TLS-re-encrypting CDNs that
    /// connect with a distinct origin SNI.
    #[inline]
    #[must_use]
    pub fn enforce_sni_host_match(mut self, enforce: bool) -> Self {
        self.compiled_state = OnceLock::new();
        self.enforce_sni_host_match = enforce;
        self
    }

    /// Rejects TLS requests targeting a DNS hostname with `421 Misdirected Request` when the
    /// client omitted the TLS SNI `server_name` extension on an SNI-capable listener (for
    /// example when hitting a fallback certificate on a multi-tenant listener).
    ///
    /// RFC 6066 §3 IP-literal authorities (`127.0.0.1`, `[::1]`) and `native-tls` listeners
    /// (which do not expose negotiated SNI) remain permitted. Disabled (`false`) by default
    /// so single-certificate TLS listeners accept SNI-less clients unless opted in.
    #[inline]
    #[must_use]
    pub fn require_tls_sni(mut self, require: bool) -> Self {
        self.compiled_state = OnceLock::new();
        self.require_tls_sni = require;
        self
    }

    /// Sets the maximum number of query key-value pairs accepted per request at service
    /// ingress (defaults to [`DEFAULT_MAX_QUERY_FIELDS`](crate::http::DEFAULT_MAX_QUERY_FIELDS),
    /// `2_048`).
    ///
    /// Requests whose query string contains more than `max_query_fields` pairs are rejected
    /// upfront with `400 Bad Request` instead of truncating trailing parameters, ensuring
    /// middleware, handlers, and downstream proxies never observe divergent views of the
    /// query string. Pass `usize::MAX` to disable this service-wide limit (individual routes
    /// can still enforce tighter bounds via [`MaxQueryFields`](crate::http::MaxQueryFields)).
    #[inline]
    #[must_use]
    pub fn max_query_fields(mut self, max_query_fields: usize) -> Self {
        self.compiled_state = OnceLock::new();
        self.max_query_fields = max_query_fields;
        self
    }

    /// Enables strict ingress validation across path normalization and TLS SNI alignment
    /// (already active by default on [`Self::new`]):
    ///
    /// - [`Self::reject_dot_segments`]`(true)` (`400 Bad Request` on raw or encoded `.` / `..`)
    /// - [`Self::reject_encoded_backslashes`]`(true)` (`400 Bad Request` on `%5c` / `%5C`)
    /// - [`Self::enforce_sni_host_match`]`(true)` (`421 Misdirected Request` on TLS SNI vs `Host`
    ///   mismatch)
    ///
    /// Individual options can still be adjusted afterwards (for example
    /// `Service::new(router).enforce_sni_host_match(false)` behind a CDN that uses a distinct
    /// origin SNI).
    #[inline]
    #[must_use]
    pub fn strict(self) -> Self {
        self.reject_dot_segments(true)
            .reject_encoded_backslashes(true)
            .enforce_sni_host_match(true)
    }

    /// Opts out of the default strict ingress guards, enabling RFC 3986 dot-segment folding,
    /// percent-encoded backslash (`%5c`) passthrough, and permissive TLS SNI-to-`Host` handling:
    ///
    /// - [`Self::reject_dot_segments`]`(false)`
    /// - [`Self::reject_encoded_backslashes`]`(false)`
    /// - [`Self::enforce_sni_host_match`]`(false)`
    #[inline]
    #[must_use]
    pub fn permissive(self) -> Self {
        self.reject_dot_segments(false)
            .reject_encoded_backslashes(false)
            .enforce_sni_host_match(false)
            .require_tls_sni(false)
    }

    /// Initialize the cached routing plan if necessary and report its coverage.
    #[must_use]
    pub fn router_compilation(&self) -> RouterCompilation {
        self.shared_state().compiled_router.report()
    }

    #[inline]
    fn shared_state(&self) -> Arc<HyperHandlerState> {
        self.compiled_state
            .get_or_init(|| {
                let compiled_router = RoutingPlan::new(&self.router, &self.hoops);
                Arc::new(HyperHandlerState {
                    router: self.router.clone(),
                    compiled_router,
                    catcher: self.catcher.clone(),
                    hoops: Arc::from(self.hoops.as_slice()),
                    allowed_media_types: self.allowed_media_types.clone(),
                    reject_dot_segments: self.reject_dot_segments,
                    reject_encoded_backslashes: self.reject_encoded_backslashes,
                    enforce_sni_host_match: self.enforce_sni_host_match,
                    require_tls_sni: self.require_tls_sni,
                    max_query_fields: self.max_query_fields,
                })
            })
            .clone()
    }

    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn hyper_handler(
        &self,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
        http_scheme: Scheme,
        fuse_config: Option<FuseConfig>,
        conn_ctrl: ConnCtrl,
        alt_svc_h3: Option<HeaderValue>,
    ) -> HyperHandler {
        HyperHandler {
            local_addr,
            remote_addr,
            http_scheme,
            state: self.shared_state(),
            fuse_config,
            conn_ctrl,
            alt_svc_h3,
        }
    }
    /// Handle a synthetic or in-process [`Request`] directly without a socket listener.
    #[inline]
    pub async fn handle(&self, request: impl Into<Request> + Send) -> Response {
        let request = request.into();
        let conn_ctrl = request.conn_ctrl().cloned().unwrap_or_default();
        self.hyper_handler(
            request.local_addr.clone(),
            request.remote_addr.clone(),
            request.scheme.clone(),
            None,
            conn_ctrl,
            None,
        )
        .handle(request)
        .await
    }
}

impl<T> From<T> for Service
where
    T: Into<Arc<Router>>,
{
    #[inline]
    fn from(router: T) -> Self {
        Self::new(router)
    }
}

#[doc(hidden)]
pub(crate) struct HyperHandlerState {
    pub(crate) router: Arc<Router>,
    pub(crate) compiled_router: RoutingPlan,
    pub(crate) catcher: Option<Arc<Catcher>>,
    pub(crate) hoops: Arc<[Arc<dyn Handler>]>,
    pub(crate) allowed_media_types: Arc<Vec<Mime>>,
    pub(crate) reject_dot_segments: bool,
    pub(crate) reject_encoded_backslashes: bool,
    pub(crate) enforce_sni_host_match: bool,
    pub(crate) require_tls_sni: bool,
    pub(crate) max_query_fields: usize,
}

enum RouteMiss {
    InvalidAuthority,
    MisdirectedRequest,
    InvalidPath,
    TooManyQueryFields,
    NotFound,
    MethodNotAllowed(Vec<Method>),
}

fn is_valid_host_header_value(host: &HeaderValue) -> bool {
    host.is_empty() || crate::http::request::parse_valid_host_header(host).is_some()
}

fn has_invalid_authority(req: &Request) -> bool {
    if req
        .raw_uri()
        .authority()
        .is_some_and(|authority| !crate::http::request::is_valid_http_authority(authority))
    {
        return true;
    }
    let mut hosts = req.headers().get_all(http::header::HOST).iter();
    if let Some(first_host) = hosts.next() {
        // RFC 9112 §3.2 forbids multiple Host header field lines.
        if hosts.next().is_some() || !is_valid_host_header_value(first_host) {
            return true;
        }
        // RFC 9113 §8.3.1 / RFC 9114 §4.3.1: when both `:authority` and `Host` are
        // present on HTTP/2+, a non-empty `Host` value must match `:authority`
        // case-insensitively.
        if req.version() >= http::Version::HTTP_2
            && !first_host.is_empty()
            && let Some(authority) = req.raw_uri().authority()
            && !first_host
                .as_bytes()
                .eq_ignore_ascii_case(authority.as_str().as_bytes())
        {
            return true;
        }
    }
    false
}

fn has_sni_host_mismatch(req: &Request, conn: &ConnCtrl, require_tls_sni: bool) -> bool {
    let Some(tls_info) = req.tls_info().or_else(|| conn.tls_info()) else {
        return false;
    };

    let uri_host = req.raw_uri().authority().map(|auth| {
        auth.host()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
    });

    let header_host = match req.headers().get(http::header::HOST) {
        Some(val) if val.is_empty() => None,
        Some(val) => {
            let Some(parsed) = crate::http::request::parse_valid_host_header(val) else {
                return true;
            };
            Some(
                parsed
                    .host()
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .trim_end_matches('.')
                    .to_owned(),
            )
        }
        None => None,
    };

    let Some(sni) = tls_info.server_name() else {
        if !require_tls_sni || !tls_info.sni_supported {
            return false;
        }
        // RFC 6066 §3 forbids sending DNS `HostName` SNI for IPv4/IPv6 literals, so an
        // SNI-less handshake is valid only when the request targets an unambiguous IP
        // literal authority rather than a DNS virtual host.
        if req.has_ambiguous_authority() || (uri_host.is_none() && header_host.is_none()) {
            return true;
        }
        if let Some(uh) = uri_host
            && uh.parse::<std::net::IpAddr>().is_err()
        {
            return true;
        }
        if let Some(ref hh) = header_host
            && hh.parse::<std::net::IpAddr>().is_err()
        {
            return true;
        }
        return false;
    };
    let sni_host = sni.trim_end_matches('.');
    if sni_host.is_empty() || req.has_ambiguous_authority() {
        return true;
    }

    if uri_host.is_none() && header_host.is_none() {
        return true;
    }
    if let Some(uh) = uri_host
        && !uh.eq_ignore_ascii_case(sni_host)
    {
        return true;
    }
    if let Some(ref hh) = header_host
        && !hh.eq_ignore_ascii_case(sni_host)
    {
        return true;
    }
    false
}

impl HyperHandlerState {
    async fn route(&self, req: &mut Request, conn: &ConnCtrl) -> Result<FlowCtrl, RouteMiss> {
        if has_invalid_authority(req) {
            return Err(RouteMiss::InvalidAuthority);
        }
        if (self.enforce_sni_host_match || self.require_tls_sni)
            && has_sni_host_mismatch(req, conn, self.require_tls_sni)
        {
            return Err(RouteMiss::MisdirectedRequest);
        }
        if crate::http::request::query_fields_exceed(req.raw_uri().query(), req.max_query_fields())
        {
            return Err(RouteMiss::TooManyQueryFields);
        }
        let (result, mut params) = match &self.compiled_router {
            RoutingPlan::Full(compiled) => {
                let mut path_state = PathState::for_service_with_options(
                    req.raw_uri().path(),
                    self.reject_dot_segments,
                    self.reject_encoded_backslashes,
                )
                .ok_or(RouteMiss::InvalidPath)?;
                let matched = compiled.match_for_service(req, &mut path_state);
                let params = path_state.params;
                let result = match matched {
                    CompiledServiceMatch::Matched(leaf) => {
                        #[cfg(feature = "matched-path")]
                        {
                            req.matched_path = if leaf.matched_path.is_empty() {
                                MatchedPath::Empty
                            } else {
                                MatchedPath::Shared(leaf.matched_path.clone())
                            };
                        }
                        Ok(FlowCtrl::with_chain(
                            leaf.service_chain.clone(),
                            conn.clone(),
                        ))
                    }
                    CompiledServiceMatch::MethodNotAllowed(methods) => {
                        Err(RouteMiss::MethodNotAllowed(methods))
                    }
                    CompiledServiceMatch::NotFound => Err(RouteMiss::NotFound),
                };
                (result, params)
            }
            RoutingPlan::Partial(plan) => {
                // Filters may rewrite the URI. Keep the original path for HEAD and 405 probes.
                // PathAndQuery::path() would turn an empty URI path into "/".
                let raw = req.raw_uri();
                let original = if raw.path().is_empty() {
                    None
                } else {
                    raw.path_and_query().cloned()
                };
                let path = original.as_ref().map_or("", |pq| pq.path());
                let (matched, params) = self.detect_dynamic(req, path, plan).await?;
                let result = if let Some(chain) = matched {
                    Ok(FlowCtrl::with_chain(chain, conn.clone()))
                } else {
                    let methods = self.router.allowed_methods(req, path, Some(plan)).await;
                    if methods.is_empty() {
                        Err(RouteMiss::NotFound)
                    } else {
                        Err(RouteMiss::MethodNotAllowed(methods))
                    }
                };
                (result, params)
            }
        };

        if result.is_ok() || !self.hoops.is_empty() {
            params.seal();
            req.params = params;
        }
        result
    }

    // Method discovery parses its own path. Finish detection first so the two
    // PathState buffers do not overlap in the request future.
    async fn detect_dynamic(
        &self,
        req: &mut Request,
        path: &str,
        plan: &PartialRouter,
    ) -> Result<(Option<Arc<[Arc<dyn Handler>]>>, PathParams), RouteMiss> {
        let mut path_state = PathState::for_service_with_options(
            path,
            self.reject_dot_segments,
            self.reject_encoded_backslashes,
        )
        .ok_or(RouteMiss::InvalidPath)?;
        #[cfg(feature = "matched-path")]
        {
            path_state.record_matched_parts = plan.needs_matched_parts();
        }
        let mut matched = self
            .router
            .detect_service(req, &mut path_state, plan, false)
            .await;
        if matched.is_none() && req.method() == Method::HEAD {
            path_state = PathState::from_borrowed_path(path);
            #[cfg(feature = "matched-path")]
            {
                path_state.record_matched_parts = plan.needs_matched_parts();
            }
            matched = self
                .router
                .detect_service(req, &mut path_state, plan, true)
                .await;
        }
        #[cfg(feature = "matched-path")]
        if let Some(node) = matched {
            req.matched_path = if let Some(matched_path) = &node.matched_path {
                if matched_path.is_empty() {
                    MatchedPath::Empty
                } else {
                    MatchedPath::Shared(matched_path.clone())
                }
            } else if path_state.matched_parts.is_empty() {
                MatchedPath::Empty
            } else {
                MatchedPath::Owned(path_state.matched_parts.join("/"))
            };
        }
        let chain = matched.map(|node| {
            node.chain
                .clone()
                .expect("each goal has a compiled handler chain")
        });
        Ok((chain, path_state.params))
    }
}

/// Per-connection Hyper service adapter created from a [`Service`].
///
/// Passed to [`Coupler::couple`](crate::conn::Coupler::couple) so custom connection couplers can
/// drive HTTP connections through
/// [`HttpBuilder::serve_connection`](crate::conn::HttpBuilder::serve_connection)
/// or wrap [`HyperHandler`] in a custom [`hyper::service::Service`] implementation.
#[derive(Clone)]
pub struct HyperHandler {
    pub(crate) local_addr: SocketAddr,
    pub(crate) remote_addr: SocketAddr,
    pub(crate) http_scheme: Scheme,
    pub(crate) state: Arc<HyperHandlerState>,
    pub(crate) fuse_config: Option<FuseConfig>,
    pub(crate) conn_ctrl: ConnCtrl,
    pub(crate) alt_svc_h3: Option<HeaderValue>,
}
impl Debug for HyperHandler {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("HyperHandler")
            .field("local_addr", &self.local_addr)
            .field("remote_addr", &self.remote_addr)
            .field("http_scheme", &self.http_scheme)
            .field("router", &self.state.router)
            .field("catcher", &self.state.catcher)
            .field("allowed_media_types", &self.state.allowed_media_types)
            .field("alt_svc_h3", &self.alt_svc_h3)
            .finish()
    }
}
impl HyperHandler {
    /// Returns the local socket address of the accepted connection.
    #[inline]
    #[must_use]
    pub fn local_addr(&self) -> &SocketAddr {
        &self.local_addr
    }

    /// Returns the remote peer address of the accepted connection.
    #[inline]
    #[must_use]
    pub fn remote_addr(&self) -> &SocketAddr {
        &self.remote_addr
    }

    /// Returns the transport HTTP scheme (`http` or `https`) of the accepted connection.
    #[inline]
    #[must_use]
    pub fn http_scheme(&self) -> &Scheme {
        &self.http_scheme
    }

    /// Returns the fuse configuration active on the accepted connection, if any.
    #[inline]
    #[must_use]
    pub fn fuse_config(&self) -> Option<FuseConfig> {
        self.fuse_config
    }

    /// Returns the connection lifecycle controller shared with this connection.
    #[inline]
    #[must_use]
    pub fn conn_ctrl(&self) -> &ConnCtrl {
        &self.conn_ctrl
    }

    /// Handle [`Request`] and returns [`Response`].
    pub fn handle(&self, mut req: Request) -> impl Future<Output = Response> + 'static {
        let state = self.state.clone();
        let conn_ctrl = self.conn_ctrl.clone();
        req.local_addr = self.local_addr.clone();
        req.remote_addr = self.remote_addr.clone();
        if req.max_query_fields.is_none() {
            req.max_query_fields = Some(state.max_query_fields);
        }
        // Expose the connection control inline on the request so protocol-upgrade handlers
        // (e.g. WebSocket) and `Request::tls_info` can inspect it without allocating an
        // `http::Extensions` map on every request.
        req.conn_ctrl = Some(conn_ctrl.clone());
        #[cfg(feature = "response-observers")]
        let response_observers = Arc::new(crate::http::request::ResponseObservers::default());
        #[cfg(feature = "response-observers")]
        {
            req.response_observers = Arc::downgrade(&response_observers);
        }
        #[cfg(not(feature = "cookie"))]
        let mut res = Response::new();
        #[cfg(feature = "cookie")]
        let mut res = Response::with_request_cookies(&req);
        if let Some(alt_svc_h3) = &self.alt_svc_h3
            && !res.headers().contains_key(ALT_SVC)
        {
            res.headers_mut().insert(ALT_SVC, alt_svc_h3.clone());
        }
        let mut depot = Depot::new();

        async move {
            let mut allowed = Vec::new();
            match state.route(&mut req, &conn_ctrl).await {
                Ok(mut ctrl) => {
                    ctrl.call_next(&mut req, &mut depot, &mut res).await;
                    res.status_code.get_or_insert(StatusCode::OK);
                }
                Err(miss) => {
                    let (status, error_brief) = match miss {
                        RouteMiss::InvalidAuthority => {
                            (StatusCode::BAD_REQUEST, "invalid request authority")
                        }
                        RouteMiss::MisdirectedRequest => (
                            StatusCode::MISDIRECTED_REQUEST,
                            "request host does not match TLS SNI",
                        ),
                        RouteMiss::InvalidPath => (StatusCode::BAD_REQUEST, "invalid request path"),
                        RouteMiss::TooManyQueryFields => {
                            (StatusCode::BAD_REQUEST, "too many query parameters")
                        }
                        RouteMiss::NotFound => (StatusCode::NOT_FOUND, ""),
                        RouteMiss::MethodNotAllowed(methods) => {
                            allowed = methods;
                            (StatusCode::METHOD_NOT_ALLOWED, "")
                        }
                    };
                    res.status_code = Some(status);
                    if !state.hoops.is_empty() {
                        let mut ctrl = FlowCtrl::with_baseline_chain(
                            state.hoops.clone(),
                            conn_ctrl.clone(),
                            status,
                        );
                        ctrl.call_next(&mut req, &mut depot, &mut res).await;
                        res.status_code.get_or_insert(status);
                    }
                    if res.status_code == Some(status) && res.body.is_none() {
                        if status == StatusCode::BAD_REQUEST {
                            res.render(StatusError::bad_request().brief(error_brief));
                        } else if status == StatusCode::MISDIRECTED_REQUEST {
                            res.render(StatusError::misdirected_request().brief(error_brief));
                        }
                    }
                }
            }

            if !state.allowed_media_types.is_empty()
                && let Some(ctype) = res
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|c| c.to_str().ok())
                    .and_then(|c| c.parse::<Mime>().ok())
            {
                let mut is_allowed = false;
                for mime in &*state.allowed_media_types {
                    if mime.type_() == ctype.type_() && mime.subtype() == ctype.subtype() {
                        is_allowed = true;
                        break;
                    }
                }
                if !is_allowed {
                    // Discard the rejected representation and let the catcher
                    // produce the error response, even when the old body was nonempty.
                    res.render(StatusError::unsupported_media_type());
                }
            }

            let status_code = *res.status_code.get_or_insert(StatusCode::NOT_FOUND);
            let has_error = status_code.is_client_error() || status_code.is_server_error();
            if res.body.is_none()
                && status_code == StatusCode::OK
                && !res.headers().contains_key(CONTENT_TYPE)
                && [Method::GET, Method::POST, Method::PATCH, Method::PUT].contains(req.method())
            {
                tracing::warn!(
                    path = req.uri().path(),
                    method = req.method().as_str(),
                    "http response content type header not set"
                );
            }

            if (res.body.is_none() || res.body.is_error()) && has_error {
                if let Some(catcher) = &state.catcher {
                    catcher
                        .catch(&mut req, &mut depot, &mut res, conn_ctrl)
                        .await;
                } else {
                    write_error_default(&req, &mut res, None);
                }
            }

            res.run_after_response_hooks(&req);

            let status = res.status_code.unwrap_or(StatusCode::NOT_FOUND);
            // Hyper normally infers this length while writing the body. HEAD
            // discards it here, and HTTP/3 sends the headers separately.
            if (req.method() == Method::HEAD || req.version() == http::Version::HTTP_3)
                && status != StatusCode::NOT_MODIFIED
                && !(req.method() == Method::CONNECT && status.is_success())
                && !res.headers().contains_key(http::header::CONTENT_LENGTH)
                && !res.headers().contains_key(http::header::TRANSFER_ENCODING)
                && matches!(
                    res.body.as_buffered(),
                    Some(crate::http::BufferedBody::Once(_) | crate::http::BufferedBody::Chunks(_))
                )
                && let Some(length) = res.body.size()
            {
                res.headers_mut()
                    .insert(http::header::CONTENT_LENGTH, HeaderValue::from(length));
            }
            if req.method() == Method::HEAD
                || status.is_informational()
                || matches!(
                    status,
                    StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
                )
            {
                if status.is_informational()
                    || matches!(status, StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT)
                {
                    res.headers_mut().remove(http::header::TRANSFER_ENCODING);
                }
                // Apply the same final semantics before every transport, including H3.
                res.take_body();
                if status.is_informational() || status == StatusCode::NO_CONTENT {
                    res.headers_mut().remove(http::header::CONTENT_LENGTH);
                } else if status == StatusCode::RESET_CONTENT {
                    res.headers_mut()
                        .insert(http::header::CONTENT_LENGTH, HeaderValue::from_static("0"));
                }
            }
            #[cfg(feature = "quinn")]
            {
                use bytes::Bytes;
                if let Some(session) =
                    req.extensions.remove::<Arc<
                        crate::proto::WebTransportSession<salvo_http3::quinn::Connection, Bytes>,
                    >>()
                {
                    res.extensions.insert(session);
                }
                if let Some(upgrade) = req
                    .extensions
                    .remove::<Arc<crate::http::request::PendingWebTransport>>()
                {
                    res.extensions.insert(upgrade);
                }
            }
            // Middleware and catchers can hide a resource or provide their own
            // method policy. Do not retain inferred methods after a status
            // change, and never overwrite an application-provided Allow.
            if res.status_code == Some(StatusCode::METHOD_NOT_ALLOWED)
                && !allowed.is_empty()
                && !res.headers().contains_key(http::header::ALLOW)
            {
                res.headers_mut()
                    .typed_insert(allowed.into_iter().collect::<Allow>());
            }
            #[cfg(feature = "response-observers")]
            response_observers.observe(&res);
            res
        }
    }
}

/// Named response future returned by [`HyperHandler`] when serving Hyper connections.
#[allow(missing_debug_implementations)]
pub struct HyperHandlerFuture {
    inner: Option<Pin<Box<dyn Future<Output = Response> + Send>>>,
    conn_ctrl: ConnCtrl,
}

impl Future for HyperHandlerFuture {
    type Output = Result<HyperResponse<ResBody>, hyper::Error>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Pending;
        };
        let response = ready!(inner.as_mut().poll(cx));
        this.inner = None;
        // Leave an aborted response pending until the driver closes the connection.
        // The completed dispatch future has already been removed.
        if this.conn_ctrl.is_aborted() {
            Poll::Pending
        } else {
            Poll::Ready(Ok(response.into_hyper()))
        }
    }
}

// Routing and URL generation prefer the request-target authority. Keep an
// explicit Host consistent for middleware that reads the header directly.
// Do this only on transport ingress, before any application rewrites.
fn reconcile_host(request: &mut Request) {
    use http::header::HOST;

    let Some(authority) = request.raw_uri().authority() else {
        return;
    };
    if !request.headers().contains_key(HOST) {
        return;
    }
    let host = authority.as_str();
    let mut values = request.headers().get_all(HOST).iter();
    let first = values.next();
    let single_host = first.filter(|_| values.next().is_none());
    let conflicted = single_host
        .is_none_or(|v| !v.is_empty() && !v.as_bytes().eq_ignore_ascii_case(host.as_bytes()));
    if single_host.is_some_and(|v| v.as_bytes() == host.as_bytes()) {
        return;
    }
    // Preserve invalid input so the router can reject malformed authorities,
    // duplicate Host headers, conflicting H2+ :authority/Host, or userinfo before dispatch.
    if !has_invalid_authority(request)
        && let Ok(value) = HeaderValue::from_str(host)
    {
        request.headers_mut().insert(HOST, value);
        if conflicted {
            request.ambiguous_authority = true;
        }
    }
}

impl<B> HyperService<HyperRequest<B>> for HyperHandler
where
    B: Into<ReqBody>,
{
    type Response = HyperResponse<ResBody>;
    type Error = hyper::Error;
    type Future = HyperHandlerFuture;

    #[inline]
    fn call(&self, req: HyperRequest<B>) -> Self::Future {
        // The request target is client-controlled, including its scheme in
        // absolute-form requests. Security decisions must use the listener's
        // connection scheme, independently of lazy HTTP/1 URI authority resolution.
        let scheme = self.http_scheme.clone();
        let mut request = Request::from_hyper(req, scheme);
        reconcile_host(&mut request);
        #[cfg(feature = "fix-http1-request-uri")]
        request.defer_http1_uri_fix();
        request.body.set_fuse_config(self.fuse_config);
        HyperHandlerFuture {
            inner: Some(Box::pin(self.handle(request))),
            conn_ctrl: self.conn_ctrl.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::catcher::Catcher;
    use crate::prelude::*;
    use crate::test::{ResponseExt, TestClient};

    #[test]
    fn ingress_host_follows_explicit_authority_only() {
        use http::header::HOST;
        for (target, expected, expected_ambiguous) in [
            ("https://example.org:8443/path", "example.org:8443", true),
            ("https://[::1]:8443/path", "[::1]:8443", true),
            ("https://Original.Example/path", "Original.Example", false),
            ("/relative", "original.example", false),
            (
                "http://admin.internal:x@evil.com/secret",
                "original.example",
                true,
            ),
            ("http://example.org:99999/path", "original.example", true),
            ("http://example.org:/path", "original.example", true),
        ] {
            let mut req = Request::new();
            req.headers_mut()
                .insert(HOST, "original.example".parse().unwrap());
            req.set_uri(target.parse().unwrap());
            super::reconcile_host(&mut req);
            assert_eq!(req.headers()[HOST], expected);
            assert_eq!(
                req.has_ambiguous_authority(),
                expected_ambiguous,
                "target={target}"
            );
        }
    }

    #[tokio::test]
    async fn duplicate_host_headers_and_conflicting_h2_authority_are_rejected_with_400() {
        use hyper::service::Service as _;

        #[handler]
        async fn ok_handler() -> &'static str {
            "ok"
        }

        let service = Service::new(Router::with_path("hello").get(ok_handler));
        let handler = service.hyper_handler(
            crate::conn::SocketAddr::Unknown,
            crate::conn::SocketAddr::Unknown,
            http::uri::Scheme::HTTPS,
            None,
            crate::ConnCtrl::new(),
            None,
        );

        // 1. Multiple Host headers on HTTP/1.1 -> 400 Bad Request.
        let dup_http1 = hyper::Request::builder()
            .version(http::Version::HTTP_11)
            .uri("/hello")
            .header(http::header::HOST, "public.example")
            .header(http::header::HOST, "evil.example")
            .body(crate::http::ReqBody::None)
            .unwrap();
        assert_eq!(
            handler.call(dup_http1).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );

        // 2. Conflicting `:authority` and `Host` on HTTP/2 and HTTP/3 -> 400 Bad Request.
        for version in [http::Version::HTTP_2, http::Version::HTTP_3] {
            let conflict = hyper::Request::builder()
                .version(version)
                .uri("https://public.example/hello")
                .header(http::header::HOST, "evil.example")
                .body(crate::http::ReqBody::None)
                .unwrap();
            assert_eq!(
                handler.call(conflict).await.unwrap().status(),
                StatusCode::BAD_REQUEST,
                "version={version:?}"
            );

            // Case-insensitive match between `:authority` and `Host` is permitted.
            let matching = hyper::Request::builder()
                .version(version)
                .uri("https://Public.Example:8443/hello")
                .header(http::header::HOST, "public.example:8443")
                .body(crate::http::ReqBody::None)
                .unwrap();
            assert_eq!(
                handler.call(matching).await.unwrap().status(),
                StatusCode::OK,
                "version={version:?}"
            );
        }
    }

    #[tokio::test]
    async fn userinfo_in_authority_or_host_is_rejected_with_400() {
        use hyper::service::Service as _;

        #[handler]
        async fn unreachable_admin() -> &'static str {
            panic!("userinfo authority must never reach a host-filtered route");
        }

        #[handler]
        async fn ok_ipv6() -> &'static str {
            "ipv6-ok"
        }

        for dynamic in [false, true] {
            let mut router = Router::new()
                .push(
                    Router::with_host("admin.internal")
                        .path("secret")
                        .get(unreachable_admin),
                )
                .push(
                    Router::with_host("evil.com")
                        .path("secret")
                        .get(unreachable_admin),
                )
                .push(
                    Router::new()
                        .filter(
                            crate::routing::filters::HostFilter::new("admin.internal")
                                .fallback(true),
                        )
                        .filter(crate::routing::filters::PortFilter::new(8080).fallback(true))
                        .path("fallback")
                        .get(unreachable_admin),
                )
                .push(
                    Router::with_host("[::1]")
                        .port(8080)
                        .path("ok")
                        .get(ok_ipv6),
                );
            if dynamic {
                router = router.push(Router::new().filter_fn(|_, _| false));
            }
            let service = Service::new(router);

            // Valid bracketed IPv6 with port continues to route normally.
            let mut res = TestClient::get("http://[::1]:8080/ok").send(&service).await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            assert_eq!(res.take_string().await.unwrap(), "ipv6-ok");

            let handler = service.hyper_handler(
                crate::conn::SocketAddr::Unknown,
                crate::conn::SocketAddr::Unknown,
                http::uri::Scheme::HTTP,
                None,
                crate::ConnCtrl::new(),
                None,
            );

            // HTTP/1 absolute-form & HTTP/2 / HTTP/3 `:authority` containing `userinfo@`
            // or invalid/overflowing ports (`:65536`, `:99999`, empty `:`).
            for (uri, host_header) in [
                ("http://admin.internal:x@evil.com/secret", Some("evil.com")),
                ("http://user@[::1]:8080/ok", Some("[::1]:8080")),
                ("https://admin.internal:x@evil.com/secret", None),
                ("/secret", Some("admin.internal:x@evil.com")),
                ("/ok", Some("user@[::1]:8080")),
                ("http://[::1]:8080/ok", Some("user@[::1]:8080")),
                ("http://[::1]:65536/ok", Some("[::1]:8080")),
                ("http://[::1]:99999/ok", None),
                ("http://[::1]:/ok", None),
                ("http://admin.internal:65536/secret", None),
                ("http://admin.internal:99999/secret", None),
                ("http://admin.internal:/secret", None),
                ("/secret", Some("admin.internal:65536")),
                ("/secret", Some("admin.internal:99999")),
                ("/secret", Some("admin.internal:")),
                ("/fallback", Some("admin.internal:65536")),
                ("/fallback", Some("admin.internal:99999")),
                ("/fallback", Some("admin.internal:")),
                ("http://admin.internal:65536/fallback", None),
                ("http://admin.internal:99999/fallback", None),
                ("http://admin.internal:/fallback", None),
                ("/ok", Some("[::1]:65536")),
                ("/ok", Some("[::1]:")),
            ] {
                let mut builder = hyper::Request::builder().method(http::Method::GET).uri(uri);
                if let Some(host) = host_header {
                    builder = builder.header(http::header::HOST, host);
                }
                let hyper_req = builder.body(crate::http::ReqBody::None).unwrap();
                let hyper_res = handler.call(hyper_req).await.unwrap();
                assert_eq!(
                    hyper_res.status(),
                    StatusCode::BAD_REQUEST,
                    "dynamic={dynamic} uri={uri} host={host_header:?}"
                );
                assert!(!hyper_res.headers().contains_key(http::header::ALLOW));
            }
        }
    }

    #[tokio::test]
    #[cfg(all(feature = "server", feature = "http1"))]
    async fn http1_userinfo_requests_are_rejected_over_wire() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::conn::Acceptor;

        #[handler]
        async fn unreachable_goal() {
            panic!("a userinfo request reached the router goal");
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let router = Router::new()
            .push(
                Router::with_host("admin.internal")
                    .path("{**rest}")
                    .goal(unreachable_goal),
            )
            .push(Router::with_path("{**rest}").goal(unreachable_goal));
        let task = tokio::spawn(server.try_serve(router));

        for raw_request in [
            "GET http://admin.internal:x@evil.com/secret HTTP/1.1\r\nHost: evil.com\r\nConnection: close\r\n\r\n",
            "GET /secret HTTP/1.1\r\nHost: admin.internal:x@evil.com\r\nConnection: close\r\n\r\n",
            "GET http://user@[::1]:8080/secret HTTP/1.1\r\nHost: [::1]:8080\r\nConnection: close\r\n\r\n",
            "GET /secret HTTP/1.1\r\nHost: admin.internal:65536\r\nConnection: close\r\n\r\n",
            "GET /secret HTTP/1.1\r\nHost: admin.internal:99999\r\nConnection: close\r\n\r\n",
            "GET /secret HTTP/1.1\r\nHost: admin.internal:\r\nConnection: close\r\n\r\n",
            "GET http://admin.internal:99999/secret HTTP/1.1\r\nHost: admin.internal\r\nConnection: close\r\n\r\n",
            "GET http://admin.internal:/secret HTTP/1.1\r\nHost: admin.internal\r\nConnection: close\r\n\r\n",
        ] {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client.write_all(raw_request.as_bytes()).await.unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.read_to_end(&mut response),
            )
            .await
            .unwrap()
            .unwrap();
            let response = String::from_utf8(response).unwrap();
            assert!(
                response.starts_with("HTTP/1.1 400 "),
                "{raw_request:?}: {response}"
            );
        }

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[handler]
    async fn method_probe_goal() -> &'static str {
        "ok"
    }

    #[tokio::test]
    #[cfg(all(feature = "server", feature = "http1"))]
    async fn invalid_paths_are_rejected_over_http_before_routing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::conn::Acceptor;

        #[handler]
        async fn unreachable_goal() {
            panic!("an invalid path reached the router goal");
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let task =
            tokio::spawn(server.try_serve(Router::with_path("{**rest}").goal(unreachable_goal)));
        for method in ["GET", "POST", "HEAD", "OPTIONS"] {
            for path in [
                "/%00/report_note/secret.txt",
                "/%FF/report_note/secret.txt",
                "/report_note\\secret.txt",
            ] {
                let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
                client.write_all(format!(
                    "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ).as_bytes()).await.unwrap();
                let mut response = Vec::new();
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.read_to_end(&mut response),
                )
                .await
                .unwrap()
                .unwrap();
                let response = String::from_utf8(response).unwrap();
                assert!(
                    response.starts_with("HTTP/1.1 400 "),
                    "{method} {path}: {response}"
                );
                assert!(
                    !response.to_ascii_lowercase().contains("\r\nallow:"),
                    "{method} {path}"
                );
            }
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn empty_response_warning_omits_query_secrets() {
        #[handler]
        async fn empty() {}
        let response = TestClient::get("http://localhost/warning-path?token=private-query-marker")
            .send(Router::with_path("warning-path").get(empty))
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert!(logs_contain("http response content type header not set"));
        assert!(logs_contain("/warning-path"));
        assert!(!logs_contain("private-query-marker"));
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn empty_success_codes_do_not_warn_about_content_type() {
        #[handler]
        async fn empty(req: &mut Request, res: &mut Response) {
            res.status_code(StatusCode::from_u16(req.query("status").unwrap()).unwrap());
        }
        let service = Service::new(Router::new().post(empty));
        for status in [201, 202, 204, 205] {
            let response = TestClient::post(format!("http://localhost/?status={status}"))
                .send(&service)
                .await;
            assert_eq!(response.status_code.unwrap().as_u16(), status);
        }
        assert!(!logs_contain("http response content type header not set"));
    }

    #[tokio::test]
    async fn rejected_media_type_uses_default_catcher_and_discards_body() {
        #[handler]
        async fn disallowed(req: &mut Request, res: &mut Response) {
            if req.uri().path() == "/error" {
                res.status_code(StatusCode::BAD_REQUEST);
            }
            if req.uri().path() != "/empty" {
                res.render("discarded original representation");
            }
            res.add_header("content-type", "application/json", true)
                .unwrap();
            // Metadata prepared by a compressor or proxy must not describe
            // the replacement error representation.
            res.add_header("content-encoding", "gzip", true).unwrap();
            res.add_header("content-length", "1", true).unwrap();
        }
        let service = Service::new(Router::with_path("{**path}").goal(disallowed))
            .allowed_media_types(vec![mime::TEXT_PLAIN]);
        for path in ["empty", "body", "error"] {
            let mut response = TestClient::get(format!("http://localhost/{path}"))
                .send(&service)
                .await;
            assert_eq!(
                response.status_code,
                Some(StatusCode::UNSUPPORTED_MEDIA_TYPE)
            );
            assert!(!response.headers().contains_key("content-encoding"));
            assert!(!response.headers().contains_key("content-length"));
            // ResponseExt decodes according to Content-Encoding, so this also
            // verifies that clients can read the replacement representation.
            let body = response.take_string().await.unwrap();
            assert!(body.contains("Unsupported Media Type"));
            assert!(!body.contains("discarded original representation"));
        }
        let response = TestClient::head("http://localhost/body")
            .send(&service)
            .await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert!(response.body.is_none());
        assert!(!response.headers().contains_key("content-encoding"));
        // HEAD describes the catcher's replacement, never the rejected body.
        let get = TestClient::get("http://localhost/body")
            .send(&service)
            .await;
        assert_eq!(
            response.headers()["content-length"],
            get.body.size().unwrap().to_string()
        );
    }

    #[tokio::test]
    async fn rejected_media_type_runs_custom_catcher() {
        #[handler]
        async fn disallowed(req: &mut Request, res: &mut Response) {
            res.add_header("content-type", "application/json", true)
                .unwrap();
            res.render("discarded original representation");
            if req.uri().path() == "/encoded" {
                res.add_header("content-encoding", "gzip", true).unwrap();
                res.add_header("content-length", "1", true).unwrap();
            }
        }
        #[handler]
        async fn catch(res: &mut Response, ctrl: &mut FlowCtrl) {
            assert_eq!(res.status_code, Some(StatusCode::UNSUPPORTED_MEDIA_TYPE));
            assert!(!res.headers().contains_key("content-encoding"));
            assert!(!res.headers().contains_key("content-length"));
            res.render("custom media type error");
            ctrl.skip_rest();
        }
        let service = Service::new(Router::with_path("encoded").get(disallowed))
            .allowed_media_types(vec![mime::TEXT_PLAIN])
            .catcher(Catcher::default().hoop(catch));
        let mut response = TestClient::get("http://localhost/encoded")
            .send(&service)
            .await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
        assert_eq!(
            response.take_string().await.unwrap(),
            "custom media type error"
        );

        let mut allowed = TestClient::get("http://localhost/")
            .send(
                &Service::new(Router::new().get(disallowed))
                    .allowed_media_types(vec![mime::APPLICATION_JSON]),
            )
            .await;
        assert_eq!(allowed.status_code, Some(StatusCode::OK));
        assert_eq!(
            allowed.take_string().await.unwrap(),
            "discarded original representation"
        );
    }

    #[tokio::test]
    async fn automatic_405_lists_methods_for_the_matched_resource() {
        use crate::routing::filters::MethodFilter;

        let router = Router::new()
            .push(
                Router::with_path("items")
                    .get(method_probe_goal)
                    .post(method_probe_goal)
                    .get(method_probe_goal)
                    .push(
                        Router::with_filter(MethodFilter::new("PROPFIND".parse().unwrap()))
                            .goal(method_probe_goal),
                    ),
            )
            .push(Router::with_path("other").put(method_probe_goal));
        let service = Service::new(router);
        let response = TestClient::delete("http://localhost/items")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(
            response.headers().get("allow").unwrap(),
            "GET, HEAD, POST, PROPFIND"
        );
        let response = TestClient::get("http://localhost/items")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert!(response.headers().get("allow").is_none());
    }

    #[tokio::test]
    async fn automatic_405_keeps_the_original_path_after_a_filter_rewrites_the_uri() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for (original, rewritten, status, allow) in [
            ("missing", "items", StatusCode::NOT_FOUND, None),
            (
                "items",
                "missing",
                StatusCode::METHOD_NOT_ALLOWED,
                Some("GET, HEAD"),
            ),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = calls.clone();
            let router = Router::new()
                .push(Router::new().filter_fn(move |req, _| {
                    observed.fetch_add(1, Ordering::Relaxed);
                    *req.uri_mut() = format!("http://localhost/{rewritten}").parse().unwrap();
                    false
                }))
                .push(Router::with_path("items").get(method_probe_goal));
            let response = TestClient::delete(format!("http://localhost/{original}"))
                .send(router)
                .await;
            assert_eq!(response.status_code, Some(status));
            assert_eq!(
                response
                    .headers()
                    .get("allow")
                    .map(|value| value.to_str().unwrap()),
                allow,
            );
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn path_captures_survive_uri_rewrite_in_compiled_and_dynamic_dispatch() {
        #[handler]
        async fn inspect(req: &mut Request) -> String {
            req.set_uri("/rewritten".parse().unwrap());
            let id = req.param::<String>("id").unwrap_or_default();
            let tail = req
                .params()
                .tail_segments()
                .map(|parts| parts.collect::<Vec<_>>().join("|"))
                .unwrap_or_default();
            let raw_tail = req
                .params()
                .tail_raw_segments()
                .map(|parts| parts.collect::<Vec<_>>().join("|"))
                .unwrap_or_default();
            format!("{id};{tail};{raw_tail}")
        }

        #[handler]
        async fn observe_invalid(req: &mut Request, res: &mut Response) {
            if res.status_code == Some(StatusCode::BAD_REQUEST) {
                assert_eq!(req.param::<String>("prior").as_deref(), Some("untouched"));
                res.headers_mut()
                    .insert("x-invalid-path", http::HeaderValue::from_static("seen"));
            }
        }

        for dynamic in [false, true] {
            let mut router = Router::new()
                .push(Router::with_path("static").get(inspect))
                .push(Router::with_path("param/{id}").get(inspect))
                .push(Router::with_path("tail/{**rest}").get(inspect));
            if dynamic {
                router = router.push(Router::new().filter_fn(|_, _| false));
            }
            let service = Service::new(router)
                .hoop(observe_invalid)
                .reject_dot_segments(true);
            assert_eq!(
                matches!(
                    service.router_compilation(),
                    crate::routing::RouterCompilation::Full { .. }
                ),
                !dynamic
            );

            for (path, expected) in [
                ("/static", ";;"),
                ("/param/%E4%BD%A0%E5%A5%BD", "你好;;"),
                ("/tail/a%2Fb/c/", ";a/b|c|;a%2Fb|c|"),
            ] {
                let mut response = TestClient::get(format!("http://localhost{path}"))
                    .send(&service)
                    .await;
                assert_eq!(response.status_code, Some(StatusCode::OK));
                assert_eq!(response.take_string().await.unwrap(), expected);
            }

            for path in ["/param/%FF", "/public/../static", "/public/%2e%2e/static"] {
                let mut req = TestClient::get("http://localhost/").build();
                req.set_uri(format!("http://localhost{path}").parse().unwrap());
                req.params_mut().insert("prior", "untouched".to_owned());
                let response = service.handle(req).await;
                assert_eq!(
                    response.status_code,
                    Some(StatusCode::BAD_REQUEST),
                    "{path}"
                );
                assert_eq!(response.headers().get("x-invalid-path").unwrap(), "seen");
                assert!(!response.headers().contains_key("allow"));
            }
        }
    }

    #[tokio::test]
    async fn dynamic_filters_preserve_an_empty_uri_path() {
        use crate::routing::PathState;

        let router = Router::new()
            .filter_fn(|req, state| *state == PathState::from_borrowed_path(req.uri().path()))
            .goal(method_probe_goal);
        let mut req = Request::new();
        req.set_uri(http::Uri::from_parts(http::uri::Parts::default()).unwrap());
        assert_eq!(req.uri().path(), "");
        let res = Service::new(router).handle(req).await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }

    #[tokio::test]
    async fn head_fallback_keeps_the_original_path_after_a_filter_rewrites_the_uri() {
        #[handler]
        async fn inspect(req: &mut Request, res: &mut Response) {
            assert_eq!(req.method(), http::Method::HEAD);
            assert_eq!(req.uri().path(), "/rewritten");
            res.headers_mut()
                .insert("x-id", req.param::<String>("id").unwrap().parse().unwrap());
            res.render("body");
        }
        let router = Router::new()
            .push(Router::new().filter_fn(|req, _| {
                req.set_uri("/rewritten".parse().unwrap());
                false
            }))
            .push(Router::with_path("items/{id}").get(inspect));
        let service = Service::new(router);
        assert!(matches!(
            service.router_compilation(),
            crate::routing::RouterCompilation::Partial { .. }
        ));
        let response = TestClient::head("http://localhost/items/42")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.headers().get("x-id").unwrap(), "42");
        assert!(response.body.is_none());
    }

    #[tokio::test]
    async fn automatic_405_checks_filters_after_methods_and_requires_a_goal() {
        use crate::http::uri::Scheme;
        use crate::routing::filters;

        let router = Router::new()
            .push(
                Router::with_filter(filters::get())
                    .path("files/{id:num}")
                    .host("example.com")
                    .port(8080)
                    .scheme(Scheme::HTTPS)
                    .goal(method_probe_goal),
            )
            .push(
                Router::with_filter(filters::post())
                    .path("files/missing")
                    .goal(method_probe_goal),
            )
            .push(Router::with_filter(filters::delete()).path("files/{id:num}"));
        let service = Service::new(router);
        let response = TestClient::put("https://example.com:8080/files/12")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(response.headers().get("allow").unwrap(), "GET, HEAD");
        let response = TestClient::put("https://other.example:8080/files/12")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND));
        assert!(response.headers().get("allow").is_none());

        let response = TestClient::put("http://localhost/a")
            .send(Router::with_path("a"))
            .await;
        assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND));
        assert!(response.headers().get("allow").is_none());
    }

    #[tokio::test]
    async fn automatic_405_understands_composite_method_filters() {
        use crate::routing::{Filter, filters};

        let filter = filters::get()
            .and(filters::path("a"))
            .or(filters::post().and(filters::path("a")));
        let response = TestClient::delete("http://localhost/a")
            .send(Router::with_filter(filter).goal(method_probe_goal))
            .await;
        assert_eq!(response.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(response.headers().get("allow").unwrap(), "GET, HEAD, POST");
    }

    #[tokio::test]
    async fn automatic_405_does_not_replay_opaque_callbacks() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::http::Method;
        use crate::routing::filters::{self, CharsWispBuilder, PathFilter};

        let called = Arc::new(AtomicUsize::new(0));
        let callback_called = called.clone();
        let chars_called = called.clone();
        PathFilter::register_wisp_builder(
            "allow_probe_counter",
            CharsWispBuilder::new(move |_| {
                chars_called.fetch_add(1, Ordering::Relaxed);
                true
            }),
        );
        let router = Router::new()
            .push(
                Router::with_filter(filters::get())
                    .path("a")
                    .filter_fn(move |req, _| {
                        assert_eq!(req.method(), Method::DELETE);
                        callback_called.fetch_add(1, Ordering::Relaxed);
                        true
                    })
                    .goal(method_probe_goal),
            )
            .push(
                Router::with_filter(filters::put())
                    .path("{id:allow_probe_counter}")
                    .goal(method_probe_goal),
            )
            .push(Router::with_path("a").post(method_probe_goal));
        let response = TestClient::delete("http://localhost/a").send(router).await;
        assert_eq!(response.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(response.headers().get("allow").unwrap(), "POST");
        assert_eq!(called.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn automatic_405_does_not_treat_unknown_as_a_failed_or_branch() {
        use crate::routing::{Filter, filters};

        let shadowed = filters::FnFilter(
            |_: &mut Request, state: &mut crate::routing::PathState<'_>| {
                state.forward(2);
                true
            },
        )
        .or(filters::path("a"))
        .and(filters::path("b"));
        let router = Router::new()
            .push(
                Router::with_filter(filters::get())
                    .filter(shadowed)
                    .goal(method_probe_goal),
            )
            .push(Router::with_path("a/b").post(method_probe_goal));
        let response = TestClient::delete("http://localhost/a/b")
            .send(router)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(response.headers().get("allow").unwrap(), "POST");
    }

    #[tokio::test]
    async fn automatic_405_preserves_nested_method_constraints() {
        use crate::routing::filters;

        let router = Router::new()
            .push(
                Router::with_filter(filters::get())
                    .push(Router::with_path("a").get(method_probe_goal)),
            )
            .push(
                Router::with_filter(filters::patch())
                    .push(Router::with_path("a").post(method_probe_goal)),
            );
        let response = TestClient::delete("http://localhost/a").send(router).await;
        assert_eq!(response.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(response.headers().get("allow").unwrap(), "GET, HEAD");
    }

    #[tokio::test]
    async fn clearing_the_fallback_status_preserves_method_discovery() {
        #[handler]
        async fn clear_status(req: &mut Request, res: &mut Response) {
            assert!(req.params().is_empty());
            let status = res.status_code.take().unwrap();
            res.add_header("x-fallback", status.as_str(), true).unwrap();
        }

        for dynamic in [false, true] {
            let mut router =
                Router::new().push(Router::with_path("items/{id}").get(method_probe_goal));
            if dynamic {
                router = router.push(Router::new().filter_fn(|_, _| false));
            }
            let service = Service::new(router).hoop(clear_status);
            for (path, status, allow) in [
                ("missing", StatusCode::NOT_FOUND, None),
                (
                    "items/42",
                    StatusCode::METHOD_NOT_ALLOWED,
                    Some("GET, HEAD"),
                ),
            ] {
                let mut req = TestClient::delete(format!("http://localhost/{path}")).build();
                req.params_mut().insert("prior", "stale".to_owned());
                let res = service.handle(req).await;
                assert_eq!(res.status_code, Some(status));
                assert_eq!(res.headers()["x-fallback"], status.as_str());
                assert_eq!(
                    res.headers().get("allow").map(|v| v.to_str().unwrap()),
                    allow
                );
            }
        }
    }

    #[tokio::test]
    async fn automatic_405_defers_to_service_middleware() {
        use crate::http::Method;

        #[handler]
        async fn hide(req: &mut Request, res: &mut Response) {
            assert_eq!(req.method(), Method::DELETE);
            res.status_code(StatusCode::NOT_FOUND);
        }
        #[handler]
        async fn explicit(req: &mut Request, res: &mut Response) {
            assert_eq!(req.method(), Method::DELETE);
            res.status_code(StatusCode::METHOD_NOT_ALLOWED);
            res.headers_mut()
                .insert("allow", "OPTIONS".parse().unwrap());
        }

        let service = Service::new(Router::with_path("a").get(method_probe_goal)).hoop(hide);
        let response = TestClient::delete("http://localhost/a")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND));
        assert!(response.headers().get("allow").is_none());

        let service = Service::new(Router::with_path("a").get(method_probe_goal)).hoop(explicit);
        let response = TestClient::delete("http://localhost/a")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(response.headers().get("allow").unwrap(), "OPTIONS");
    }

    #[tokio::test]
    async fn test_service() {
        #[handler]
        async fn before1(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            res.render(Text::Plain("before1"));
            if req.query::<String>("b").unwrap_or_default() == "1" {
                ctrl.skip_rest();
            } else {
                ctrl.call_next(req, depot, res).await;
            }
        }
        #[handler]
        async fn before2(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            res.render(Text::Plain("before2"));
            if req.query::<String>("b").unwrap_or_default() == "2" {
                ctrl.skip_rest();
            } else {
                ctrl.call_next(req, depot, res).await;
            }
        }
        #[handler]
        async fn before3(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            res.render(Text::Plain("before3"));
            if req.query::<String>("b").unwrap_or_default() == "3" {
                ctrl.skip_rest();
            } else {
                ctrl.call_next(req, depot, res).await;
            }
        }
        #[handler]
        async fn hello() -> Result<&'static str, ()> {
            Ok("hello")
        }
        let router = Router::with_path("level1").hoop(before1).push(
            Router::with_hoop(before2)
                .path("level2")
                .push(Router::with_hoop(before3).path("hello").goal(hello)),
        );
        let service = Service::new(router);

        async fn access(service: &Service, b: &str) -> String {
            TestClient::get(format!("http://127.0.0.1:5801/level1/level2/hello?b={b}"))
                .send(service)
                .await
                .take_string()
                .await
                .unwrap()
        }
        let content = access(&service, "").await;
        assert_eq!(content, "before1before2before3hello");
        let content = access(&service, "1").await;
        assert_eq!(content, "before1");
        let content = access(&service, "2").await;
        assert_eq!(content, "before1before2");
        let content = access(&service, "3").await;
        assert_eq!(content, "before1before2before3");
    }

    #[tokio::test]
    async fn test_service_405_or_404_error() {
        #[handler]
        async fn login() -> &'static str {
            "login"
        }
        #[handler]
        async fn hello() -> &'static str {
            "hello"
        }
        let router = Router::new()
            .push(Router::with_path("hello").goal(hello))
            .push(
                Router::with_path("login")
                    .post(login)
                    .push(Router::with_path("user").get(login)),
            );
        let service = Service::new(router);

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let res = TestClient::put("http://127.0.0.1:5801/hello")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let res = TestClient::post("http://127.0.0.1:5801/login")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let res = TestClient::get("http://127.0.0.1:5801/login")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::METHOD_NOT_ALLOWED);

        let res = TestClient::get("http://127.0.0.1:5801/login2")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::NOT_FOUND);

        let res = TestClient::get("http://127.0.0.1:5801/login/user")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let res = TestClient::post("http://127.0.0.1:5801/login/user")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::METHOD_NOT_ALLOWED);

        let res = TestClient::post("http://127.0.0.1:5801/login/user1")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::NOT_FOUND);
    }

    /// Regression test for [#925](https://github.com/salvo-rs/salvo/pull/925).
    #[tokio::test]
    async fn test_default_status_ok_visible_to_service_middleware() {
        #[handler]
        async fn goal(res: &mut Response) {
            res.render("ok");
        }

        #[handler]
        async fn check_status(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            ctrl.call_next(req, depot, res).await;

            assert_eq!(
                res.status_code,
                Some(StatusCode::OK),
                "service middleware should observe implicit 200 after call_next"
            );
        }

        let router = Router::new().goal(goal);

        let service = Service::new(router).hoop(check_status);

        let res = TestClient::get("http://127.0.0.1:5802/")
            .send(&service)
            .await;

        assert_eq!(res.status_code, Some(StatusCode::OK));
    }

    #[tokio::test]
    async fn default_status_ok_waits_for_spliced_hooped_goal_and_skips_short_circuit() {
        #[handler]
        async fn goal(res: &mut Response) {
            res.render("ok");
        }

        #[handler]
        async fn inner_around(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            assert_eq!(res.status_code, None);
            ctrl.call_next(req, depot, res).await;
            assert_eq!(
                res.status_code,
                Some(StatusCode::OK),
                "hoop attached directly to goal must also observe implicit 200 after inner goal runs"
            );
        }

        #[handler]
        async fn short_circuit(ctrl: &mut FlowCtrl) {
            ctrl.skip_rest();
        }

        #[handler]
        async fn outer_observer(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            ctrl.call_next(req, depot, res).await;
            let seen = res
                .status_code
                .map(|s| s.as_u16().to_string())
                .unwrap_or_else(|| "none".to_owned());
            res.headers_mut()
                .insert("x-after-next", seen.parse().unwrap());
        }

        let service = Service::new(
            Router::new()
                .push(Router::with_path("spliced").get(goal.hoop(inner_around)))
                .push(Router::with_path("skipped").hoop(short_circuit).get(goal)),
        )
        .hoop(outer_observer);

        let spliced = TestClient::get("http://localhost/spliced")
            .send(&service)
            .await;
        assert_eq!(spliced.status_code, Some(StatusCode::OK));
        assert_eq!(spliced.headers()["x-after-next"], "200");

        let skipped = TestClient::get("http://localhost/skipped")
            .send(&service)
            .await;
        assert_eq!(skipped.headers()["x-after-next"], "none");
        assert_eq!(skipped.status_code, Some(StatusCode::OK));
    }

    #[test]
    fn hyper_handler_can_be_polled_again_after_a_connection_abort() {
        use std::future::Future;
        use std::task::{Context, Waker};

        use hyper::service::Service as _;

        #[handler]
        async fn abort_connection(conn: &mut crate::ConnCtrl) {
            conn.abort();
        }

        let service = Service::new(Router::new().goal(abort_connection));
        let conn = crate::ConnCtrl::new();
        let handler = service.hyper_handler(
            crate::conn::SocketAddr::Unknown,
            crate::conn::SocketAddr::Unknown,
            http::uri::Scheme::HTTP,
            None,
            conn.clone(),
            None,
        );
        let mut response =
            std::pin::pin!(handler.call(hyper::Request::new(crate::http::ReqBody::None)));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(response.as_mut().poll(&mut cx).is_pending());
        assert!(conn.is_aborted());
        assert!(response.as_mut().poll(&mut cx).is_pending());
    }

    #[tokio::test]
    async fn asterisk_form_options_preserves_star_uri_target() {
        use hyper::service::Service as _;

        use crate::http::ReqBody;

        #[handler]
        async fn inspect_uri(req: &mut Request, res: &mut Response) {
            res.render(req.uri().to_string());
        }

        let service = Service::new(Router::new()).hoop(inspect_uri);
        let handler = service.hyper_handler(
            "127.0.0.1:80"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
            "127.0.0.1:1234"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
            http::uri::Scheme::HTTP,
            None,
            crate::ConnCtrl::new(),
            None,
        );
        let req = hyper::Request::builder()
            .method(http::Method::OPTIONS)
            .uri("*")
            .header("host", "example.com")
            .body(ReqBody::None)
            .unwrap();
        let response = handler.call(req).await.unwrap();
        let mut response: Response = response.into();
        assert_eq!(response.take_string().await.unwrap(), "*");
    }

    #[tokio::test]
    async fn head_falls_back_to_get_route_when_no_explicit_head_exists() {
        #[handler]
        async fn get_only(req: &mut Request, res: &mut Response) {
            res.headers_mut()
                .insert("x-seen-method", req.method().as_str().parse().unwrap());
            res.render("full get body");
        }
        #[handler]
        async fn explicit_head(res: &mut Response) {
            res.headers_mut()
                .insert("x-head-route", http::HeaderValue::from_static("explicit"));
        }

        let service = Service::new(
            Router::new()
                .push(Router::with_path("implicit/{id}").get(get_only))
                .push(
                    Router::with_path("explicit")
                        .get(get_only)
                        .head(explicit_head),
                )
                .push(Router::with_path("post-only").post(get_only)),
        );

        let mut head_res = TestClient::head("http://localhost/implicit/42")
            .send(&service)
            .await;
        assert_eq!(head_res.status_code, Some(StatusCode::OK));
        assert_eq!(head_res.headers().get("x-seen-method").unwrap(), "HEAD");
        assert!(head_res.body.is_none());
        assert_eq!(head_res.take_string().await.unwrap(), "");

        let explicit_res = TestClient::head("http://localhost/explicit")
            .send(&service)
            .await;
        assert_eq!(explicit_res.status_code, Some(StatusCode::OK));
        assert_eq!(
            explicit_res.headers().get("x-head-route").unwrap(),
            "explicit"
        );
        assert!(explicit_res.headers().get("x-seen-method").is_none());

        let post_only_head = TestClient::head("http://localhost/post-only")
            .send(&service)
            .await;
        assert_eq!(
            post_only_head.status_code,
            Some(StatusCode::METHOD_NOT_ALLOWED)
        );
        assert_eq!(post_only_head.headers().get("allow").unwrap(), "POST");

        let post_to_get_only = TestClient::post("http://localhost/implicit/42")
            .send(&service)
            .await;
        assert_eq!(
            post_to_get_only.status_code,
            Some(StatusCode::METHOD_NOT_ALLOWED)
        );
        assert_eq!(
            post_to_get_only.headers().get("allow").unwrap(),
            "GET, HEAD"
        );
    }

    #[tokio::test]
    async fn head_fallback_evaluates_fn_custom_and_composite_filters() {
        use crate::http::Method;
        use crate::routing::{Filter, PathState, filters};

        #[derive(Debug)]
        struct CustomAsyncHeaderFilter(&'static str);

        #[crate::async_trait]
        impl Filter for CustomAsyncHeaderFilter {
            async fn filter(&self, req: &mut Request, _path: &mut PathState<'_>) -> bool {
                req.method() == Method::HEAD && req.headers().contains_key(self.0)
            }
        }

        #[handler]
        async fn get_only(req: &mut Request, res: &mut Response) {
            res.headers_mut()
                .insert("x-seen-method", req.method().as_str().parse().unwrap());
            res.render("body");
        }

        let service = Service::new(
            Router::new()
                .push(
                    Router::with_path("fn-filter")
                        .filter_fn(|req, _| {
                            req.method() == Method::HEAD && req.headers().contains_key("x-allow")
                        })
                        .get(get_only),
                )
                .push(
                    Router::with_filter(filters::path("composite").and(filters::get()).and_then(
                        |req, _| {
                            req.method() == Method::HEAD && req.headers().contains_key("x-allow")
                        },
                    ))
                    .goal(get_only),
                )
                .push(
                    Router::with_path("custom-async")
                        .filter(CustomAsyncHeaderFilter("x-allow"))
                        .get(get_only),
                ),
        );

        for path in ["fn-filter", "composite", "custom-async"] {
            let mut ok_res = TestClient::head(format!("http://localhost/{path}"))
                .add_header("x-allow", "1", true)
                .send(&service)
                .await;
            assert_eq!(ok_res.status_code, Some(StatusCode::OK), "path={path}");
            assert_eq!(ok_res.headers().get("x-seen-method").unwrap(), "HEAD");
            assert_eq!(ok_res.take_string().await.unwrap(), "");

            let rejected = TestClient::head(format!("http://localhost/{path}"))
                .send(&service)
                .await;
            assert_eq!(
                rejected.status_code,
                Some(StatusCode::NOT_FOUND),
                "path={path}"
            );
        }
    }

    #[tokio::test]
    async fn reject_dot_segments_blocks_raw_and_encoded_dot_segments() {
        #[handler]
        async fn admin() -> &'static str {
            "secret"
        }

        let service = Service::new(Router::with_path("admin").get(admin)).reject_dot_segments(true);
        for raw_target in [
            "/public/../admin",
            "/public/%2e%2e/admin",
            "/public/%2E./admin",
            "/./admin",
            "/%2e/admin",
        ] {
            let mut req = TestClient::get("http://localhost/").build();
            *req.uri_mut() = format!("http://localhost{raw_target}").parse().unwrap();
            let res = service.handle(req).await;
            assert_eq!(
                res.status_code,
                Some(StatusCode::BAD_REQUEST),
                "expected 400 for {raw_target}"
            );
        }

        let service =
            Service::new(Router::with_path("{**rest}").get(admin)).reject_dot_segments(true);
        for path in ["/admin", "/v1%2E2", "/%252e", "/a%2F..", "/admin?next=/../"] {
            let res = TestClient::get(format!("http://localhost{path}"))
                .send(&service)
                .await;
            assert_eq!(res.status_code, Some(StatusCode::OK), "{path}");
        }
    }

    #[tokio::test]
    async fn inline_conn_ctrl_and_lazy_cookies_avoid_per_request_extensions_and_jar_parse() {
        #[handler]
        async fn inspect(req: &mut Request, res: &mut Response) {
            assert!(req.conn_ctrl().is_some());
            assert!(req.extensions().is_empty());
            #[cfg(feature = "cookie")]
            {
                assert!(req.cookies.get().is_none());
                assert!(res.cookies.get().is_none());
            }
            res.render("ok");
        }

        let service = Service::new(Router::with_path("inspect").get(inspect));
        let res = TestClient::get("http://localhost/inspect")
            .add_header("cookie", "sid=abc123; theme=dark", true)
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        #[cfg(feature = "cookie")]
        assert!(res.cookies.get().is_none());
    }

    #[tokio::test]
    async fn enforce_sni_host_match_returns_421_on_mismatch_and_allows_matching_host() {
        use hyper::service::Service as _;

        use super::{ReqBody, Scheme, SocketAddr};

        #[handler]
        async fn tenant_handler(req: &mut Request, res: &mut Response) {
            let sni = req
                .tls_info()
                .and_then(|info| info.server_name())
                .unwrap_or("none");
            res.render(format!("sni={sni}"));
        }

        let service = Service::new(Router::with_path("api").get(tenant_handler))
            .enforce_sni_host_match(true)
            .require_tls_sni(true);

        let tls_conn = ConnCtrl::new();
        tls_conn.set_tls_info(crate::conn::TlsInfo {
            peer_certificates: Vec::new(),
            server_name: Some("tenant-a.example.com".into()),
            alpn_protocol: Some(b"h2".to_vec()),
            sni_supported: true,
        });

        let handler = service.hyper_handler(
            SocketAddr::Unknown,
            SocketAddr::Unknown,
            Scheme::HTTPS,
            None,
            tls_conn,
            None,
        );

        // Matching Host (including port & case/trailing-dot normalization) succeeds with 200.
        for valid_host in [
            "tenant-a.example.com",
            "Tenant-A.Example.COM:8443",
            "tenant-a.example.com.:443",
        ] {
            let ok_req = hyper::Request::builder()
                .uri("/api")
                .header(http::header::HOST, valid_host)
                .body(ReqBody::None)
                .unwrap();
            let ok_res = handler.call(ok_req).await.unwrap();
            assert_eq!(ok_res.status(), StatusCode::OK, "host={valid_host}");
        }

        // Mismatched Host, mismatched `:authority`, missing Host, or conflicting absolute-form
        // URI + Host all fail closed with `421 Misdirected Request`.
        let mismatch_host = hyper::Request::builder()
            .uri("/api")
            .header(http::header::HOST, "tenant-b.example.com")
            .body(ReqBody::None)
            .unwrap();
        let res = handler.call(mismatch_host).await.unwrap();
        assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST);

        let mismatch_h2_authority = hyper::Request::builder()
            .version(http::Version::HTTP_2)
            .uri("https://tenant-b.example.com/api")
            .body(ReqBody::None)
            .unwrap();
        let res = handler.call(mismatch_h2_authority).await.unwrap();
        assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST);

        let smuggled_absolute = hyper::Request::builder()
            .uri("https://tenant-a.example.com/api")
            .header(http::header::HOST, "tenant-b.example.com")
            .body(ReqBody::None)
            .unwrap();
        let res = handler.call(smuggled_absolute).await.unwrap();
        assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST);

        let missing_host = hyper::Request::builder()
            .uri("/api")
            .body(ReqBody::None)
            .unwrap();
        let res = handler.call(missing_host).await.unwrap();
        assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST);

        // Omitting SNI on an SNI-capable TLS listener must reject DNS virtual-host
        // requests with 421 while allowing RFC 6066 IP-literal authorities.
        let no_sni_conn = ConnCtrl::new();
        no_sni_conn.set_tls_info(crate::conn::TlsInfo {
            peer_certificates: Vec::new(),
            server_name: None,
            alpn_protocol: Some(b"h2".to_vec()),
            sni_supported: true,
        });
        let no_sni_handler = service.hyper_handler(
            SocketAddr::Unknown,
            SocketAddr::Unknown,
            Scheme::HTTPS,
            None,
            no_sni_conn,
            None,
        );
        let no_sni_dns = hyper::Request::builder()
            .uri("/api")
            .header(http::header::HOST, "tenant-a.example.com")
            .body(ReqBody::None)
            .unwrap();
        assert_eq!(
            no_sni_handler.call(no_sni_dns).await.unwrap().status(),
            StatusCode::MISDIRECTED_REQUEST
        );
        for ip_host in ["127.0.0.1:8443", "[::1]:8443"] {
            let no_sni_ip = hyper::Request::builder()
                .uri("/api")
                .header(http::header::HOST, ip_host)
                .body(ReqBody::None)
                .unwrap();
            assert_eq!(
                no_sni_handler.call(no_sni_ip).await.unwrap().status(),
                StatusCode::OK,
                "ip_host={ip_host}"
            );
        }
    }

    #[tokio::test]
    async fn reject_encoded_backslashes_blocks_percent_5c_in_full_and_dynamic_routers() {
        #[handler]
        async fn file_echo(req: &mut Request, res: &mut Response) {
            let name = req.param::<String>("name").unwrap_or_default();
            res.render(name);
        }

        fn always_true(_: &mut Request, _: &mut super::PathState<'_>) -> bool {
            true
        }

        // Test both compiled (`Full`) and opaque-filter (`Partial` / dynamic) routing plans.
        for dynamic in [false, true] {
            let router = if dynamic {
                Router::with_path("files/{name}")
                    .filter(crate::routing::filters::FnFilter(always_true))
                    .get(file_echo)
            } else {
                Router::with_path("files/{name}").get(file_echo)
            };
            let service = Service::new(router).reject_encoded_backslashes(true);

            for bad in [
                "/files/..%5csecret.txt",
                "/files/..%5Csecret.txt",
                "/files/sub%5cfile.txt",
            ] {
                let mut req = Request::new();
                *req.uri_mut() = bad.parse().unwrap();
                let res = service.handle(req).await;
                assert_eq!(
                    res.status_code,
                    Some(StatusCode::BAD_REQUEST),
                    "dynamic={dynamic} bad={bad}"
                );
            }

            let mut ok_req = Request::new();
            *ok_req.uri_mut() = "/files/report.txt".parse().unwrap();
            let ok_res = service.handle(ok_req).await;
            assert_eq!(ok_res.status_code, Some(StatusCode::OK));
        }
    }

    #[tokio::test]
    async fn service_default_is_strict_and_permissive_opts_out() {
        #[handler]
        async fn ok_handler(res: &mut Response) {
            res.render("ok");
        }

        // Default `Service::new` enforces dot-segment, `%5c`, and TLS SNI-vs-Host guards.
        for service in [
            Service::new(Router::with_path("api/{item}").get(ok_handler)),
            Service::new(Router::with_path("api/{item}").get(ok_handler))
                .permissive()
                .strict(),
        ] {
            let mut dot_req = Request::new();
            *dot_req.uri_mut() = "/public/%2e%2e/api/test".parse().unwrap();
            assert_eq!(
                service.handle(dot_req).await.status_code,
                Some(StatusCode::BAD_REQUEST)
            );

            let mut backslash_req = Request::new();
            *backslash_req.uri_mut() = "/api/foo%5cbar".parse().unwrap();
            assert_eq!(
                service.handle(backslash_req).await.status_code,
                Some(StatusCode::BAD_REQUEST)
            );

            let ctrl = crate::conn::ConnCtrl::new();
            ctrl.set_tls_info(crate::conn::TlsInfo {
                peer_certificates: Vec::new(),
                server_name: Some("a.example.com".into()),
                alpn_protocol: Some(b"h2".to_vec()),
                sni_supported: true,
            });
            let mut sni_mismatch = Request::new();
            *sni_mismatch.uri_mut() = "https://b.example.com/api/item1".parse().unwrap();
            sni_mismatch.conn_ctrl = Some(ctrl);
            assert_eq!(
                service.handle(sni_mismatch).await.status_code,
                Some(StatusCode::MISDIRECTED_REQUEST)
            );
        }

        // Explicit `.permissive()` opts out of all three guards when needed.
        let permissive = Service::new(Router::with_path("api/{item}").get(ok_handler)).permissive();

        let mut dot_req = Request::new();
        *dot_req.uri_mut() = "/public/%2e%2e/api/test".parse().unwrap();
        assert_eq!(
            permissive.handle(dot_req).await.status_code,
            Some(StatusCode::OK)
        );

        let mut backslash_req = Request::new();
        *backslash_req.uri_mut() = "/api/foo%5cbar".parse().unwrap();
        assert_eq!(
            permissive.handle(backslash_req).await.status_code,
            Some(StatusCode::OK)
        );

        let ctrl = crate::conn::ConnCtrl::new();
        ctrl.set_tls_info(crate::conn::TlsInfo {
            peer_certificates: Vec::new(),
            server_name: Some("a.example.com".into()),
            alpn_protocol: Some(b"h2".to_vec()),
            sni_supported: true,
        });
        let mut sni_mismatch = Request::new();
        *sni_mismatch.uri_mut() = "https://b.example.com/api/item1".parse().unwrap();
        sni_mismatch.conn_ctrl = Some(ctrl);
        assert_eq!(
            permissive.handle(sni_mismatch).await.status_code,
            Some(StatusCode::OK)
        );
    }

    #[tokio::test]
    async fn query_field_limits_reject_excess_and_honor_service_and_route_overrides() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use serde::Deserialize;

        use crate::extract::{Extractible as _, QueryParam};
        use crate::http::{DEFAULT_MAX_QUERY_FIELDS, MaxQueryFields, ParseError};
        use crate::prelude::Extractible;
        use crate::test::{ResponseExt, TestClient};

        fn build_query(count: usize) -> String {
            (0..count)
                .map(|idx| format!("k{idx}=v{idx}"))
                .collect::<Vec<_>>()
                .join("&")
        }

        let handler_executed = Arc::new(AtomicBool::new(false));
        let flag = handler_executed.clone();
        struct TailProbe(Arc<AtomicBool>);
        #[crate::async_trait]
        impl Handler for TailProbe {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                self.0.store(true, Ordering::SeqCst);
                let total = req.queries().len();
                let last_key = format!("k{}", total.saturating_sub(1));
                let last = req.query::<String>(&last_key).unwrap_or_default();
                res.render(format!("{total}:{last}"));
            }
        }

        // 1. Default Service limit (2_048): exact boundary succeeds without truncating the last
        //    parameter; 2_049 is rejected upfront with 400 Bad Request before handlers execute.
        let default_service = Service::new(Router::with_path("search").get(TailProbe(flag)));
        let exact_query = build_query(DEFAULT_MAX_QUERY_FIELDS);
        let mut exact_res = TestClient::get(format!("http://localhost/search?{exact_query}"))
            .send(&default_service)
            .await;
        assert_eq!(exact_res.status_code, Some(StatusCode::OK));
        assert_eq!(
            exact_res.take_string().await.unwrap(),
            format!(
                "{DEFAULT_MAX_QUERY_FIELDS}:v{}",
                DEFAULT_MAX_QUERY_FIELDS - 1
            )
        );

        handler_executed.store(false, Ordering::SeqCst);
        let over_query = build_query(DEFAULT_MAX_QUERY_FIELDS + 1);
        let over_res = TestClient::get(format!("http://localhost/search?{over_query}"))
            .send(&default_service)
            .await;
        assert_eq!(over_res.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(
            !handler_executed.load(Ordering::SeqCst),
            "over-limit query must be rejected before route/proxy handlers execute"
        );

        // 2. Custom `Service::max_query_fields`: 0 rejects non-empty queries, custom raised limit
        //    accepts > 2_048, and `MaxQueryFields` middleware can tighten a specific route.
        #[handler]
        async fn echo_count(req: &mut Request) -> String {
            req.queries().len().to_string()
        }

        let zero_service = Service::new(Router::new().get(echo_count)).max_query_fields(0);
        for empty_url in ["http://localhost/", "http://localhost/?"] {
            let mut ok = TestClient::get(empty_url).send(&zero_service).await;
            assert_eq!(ok.status_code, Some(StatusCode::OK));
            assert_eq!(ok.take_string().await.unwrap(), "0");
        }
        let non_empty = TestClient::get("http://localhost/?a=1")
            .send(&zero_service)
            .await;
        assert_eq!(non_empty.status_code, Some(StatusCode::BAD_REQUEST));

        let raised_service = Service::new(
            Router::new()
                .push(Router::with_path("wide").get(echo_count))
                .push(
                    Router::with_path("strict")
                        .hoop(MaxQueryFields::new(2))
                        .get(echo_count),
                ),
        )
        .max_query_fields(2_500);

        let wide_ok = TestClient::get(format!("http://localhost/wide?{}", build_query(2_500)))
            .send(&raised_service)
            .await;
        assert_eq!(wide_ok.status_code, Some(StatusCode::OK));
        let wide_over = TestClient::get(format!("http://localhost/wide?{}", build_query(2_501)))
            .send(&raised_service)
            .await;
        assert_eq!(wide_over.status_code, Some(StatusCode::BAD_REQUEST));

        let strict_ok = TestClient::get("http://localhost/strict?a=1&b=2")
            .send(&raised_service)
            .await;
        assert_eq!(strict_ok.status_code, Some(StatusCode::OK));
        let strict_over = TestClient::get("http://localhost/strict?a=1&b=2&c=3")
            .send(&raised_service)
            .await;
        assert_eq!(strict_over.status_code, Some(StatusCode::BAD_REQUEST));

        // 2b. Upstream middleware calling `queries_mut()` (even without modifying anything, or
        //     after mutating fields) must NOT bypass a downstream `MaxQueryFields` route bound.
        #[handler]
        async fn touch_queries_mut_noop(req: &mut Request) {
            let _ = req.queries_mut();
        }

        #[handler]
        async fn touch_queries_mut_insert(req: &mut Request) {
            req.queries_mut().insert("extra".into(), "1".into());
        }

        #[handler]
        async fn touch_queries_mut_remove(req: &mut Request) {
            let _ = req.queries_mut().remove("b");
        }

        let after_mut_service = Service::new(
            Router::new()
                .push(
                    Router::with_path("noop")
                        .hoop(touch_queries_mut_noop)
                        .hoop(MaxQueryFields::new(1))
                        .get(echo_count),
                )
                .push(
                    Router::with_path("insert")
                        .hoop(touch_queries_mut_insert)
                        .hoop(MaxQueryFields::new(1))
                        .get(echo_count),
                )
                .push(
                    Router::with_path("remove")
                        .hoop(touch_queries_mut_remove)
                        .hoop(MaxQueryFields::new(1))
                        .get(echo_count),
                ),
        );

        let noop_within = TestClient::get("http://localhost/noop?a=1")
            .send(&after_mut_service)
            .await;
        assert_eq!(noop_within.status_code, Some(StatusCode::OK));
        let noop_over = TestClient::get("http://localhost/noop?a=1&b=2")
            .send(&after_mut_service)
            .await;
        assert_eq!(
            noop_over.status_code,
            Some(StatusCode::BAD_REQUEST),
            "upstream queries_mut() without edits must not bypass MaxQueryFields(1)"
        );

        let insert_over = TestClient::get("http://localhost/insert?a=1")
            .send(&after_mut_service)
            .await;
        assert_eq!(insert_over.status_code, Some(StatusCode::BAD_REQUEST));

        let remove_wire_over = TestClient::get("http://localhost/remove?a=1&b=2")
            .send(&after_mut_service)
            .await;
        assert_eq!(remove_wire_over.status_code, Some(StatusCode::BAD_REQUEST));

        // 3. Direct Request extraction APIs (`try_queries`, `try_query`, `QueryParam`,
        //    `Option<QueryParam>`, `Extractible`, `Option<Extractible>`) fail explicitly instead of
        //    silently truncating or collapsing to `None`.
        #[derive(Debug, Deserialize, Extractible)]
        #[salvo(extract(default_source(from = "query")))]
        struct FilterQuery {
            k0: String,
        }

        let mut req = TestClient::get("http://localhost/items?k0=v0&k1=v1&k2=v2").build();
        req.set_max_query_fields(2);
        assert!(matches!(
            req.try_queries(),
            Err(ParseError::QueryFieldsExceeded { limit: 2 })
        ));
        assert!(matches!(
            req.try_query::<String>("k0"),
            Err(ParseError::QueryFieldsExceeded { limit: 2 })
        ));
        assert!(req.queries().is_empty());

        let mut depot = Depot::new();
        assert!(matches!(
            QueryParam::<String, true>::extract_with_arg(&mut req, &mut depot, "k0").await,
            Err(ParseError::QueryFieldsExceeded { limit: 2 })
        ));
        assert!(matches!(
            QueryParam::<String, false>::extract_with_arg(&mut req, &mut depot, "k0").await,
            Err(ParseError::QueryFieldsExceeded { limit: 2 })
        ));
        assert!(matches!(
            Option::<QueryParam<String>>::extract_with_arg(&mut req, &mut depot, "k0").await,
            Err(ParseError::QueryFieldsExceeded { limit: 2 })
        ));
        assert!(matches!(
            req.extract::<FilterQuery>(&mut depot).await,
            Err(ParseError::QueryFieldsExceeded { limit: 2 })
        ));
        assert!(matches!(
            Option::<FilterQuery>::extract(&mut req, &mut depot).await,
            Err(ParseError::QueryFieldsExceeded { limit: 2 })
        ));

        // Raising the per-request limit clears the earlier limit failure cleanly.
        req.set_max_query_fields(3);
        let parsed: FilterQuery = req.extract(&mut depot).await.unwrap();
        assert_eq!(parsed.k0, "v0");
        assert_eq!(req.try_query::<String>("k2").unwrap(), "v2");
    }
}
