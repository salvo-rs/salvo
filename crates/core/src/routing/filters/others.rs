use std::fmt::{self, Debug, Formatter};

use crate::async_trait;
use crate::http::uri::Scheme;
use crate::http::{Method, Request};
use crate::routing::{Filter, FilterInfo, PathState};

/// Filter by request method
#[derive(Clone, PartialEq, Eq)]
pub struct MethodFilter(pub Method);
impl MethodFilter {
    /// Create a new `MethodFilter`.
    #[must_use]
    pub fn new(method: Method) -> Self {
        Self(method)
    }
}

#[async_trait]
impl Filter for MethodFilter {
    #[inline]
    fn can_filter_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, _state: &mut PathState<'_>) -> Option<bool> {
        Some(req.method() == self.0)
    }

    #[inline]
    async fn filter(&self, req: &mut Request, _state: &mut PathState<'_>) -> bool {
        req.method() == self.0
    }

    #[inline]
    fn can_filter_head_fallback_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_head_fallback_sync(
        &self,
        _req: &mut Request,
        _state: &mut PathState<'_>,
    ) -> Option<bool> {
        Some(self.0 == Method::GET)
    }

    #[inline]
    async fn filter_head_fallback(&self, _req: &mut Request, _state: &mut PathState<'_>) -> bool {
        self.0 == Method::GET
    }
    #[inline]
    fn info(&self) -> FilterInfo {
        FilterInfo::Method(self.0.clone())
    }

    fn collect_methods(&self, methods: &mut Vec<Method>) {
        methods.push(self.0.clone());
    }

    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_for_method_sync(
        &self,
        _req: &mut Request,
        _state: &mut PathState<'_>,
        method: &Method,
    ) -> Option<Option<bool>> {
        Some(Some(method == self.0))
    }

    async fn filter_for_method(
        &self,
        _req: &mut Request,
        _state: &mut PathState<'_>,
        method: &Method,
    ) -> Option<bool> {
        Some(method == self.0)
    }
}
impl Debug for MethodFilter {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "method:{:?}", self.0)
    }
}

///  Filter by request URI scheme.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SchemeFilter {
    /// Scheme to filter.
    pub scheme: Scheme,
    /// Fallback filter result returned when the request URI has no scheme.
    pub fallback: bool,
}
impl SchemeFilter {
    /// Create a new `SchemeFilter`.
    #[must_use]
    pub fn new(scheme: Scheme) -> Self {
        Self {
            scheme,
            fallback: false,
        }
    }
    /// Sets the fallback filter result returned when the request URI has no scheme.
    #[must_use]
    pub fn fallback(mut self, fallback: bool) -> Self {
        self.fallback = fallback;
        self
    }

    /// Sets the fallback filter result returned when the request URI has no scheme.
    #[deprecated(since = "0.94.0", note = "use `SchemeFilter::fallback` instead")]
    #[must_use]
    pub fn lack(self, lack: bool) -> Self {
        self.fallback(lack)
    }
}

impl SchemeFilter {
    #[inline]
    fn matches_request(&self, req: &Request) -> bool {
        if req.has_explicit_scheme() {
            req.scheme() == &self.scheme
        } else {
            req.uri()
                .scheme()
                .map(|s| s == &self.scheme)
                .unwrap_or(self.fallback)
        }
    }
}

#[async_trait]
impl Filter for SchemeFilter {
    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_for_method_sync(
        &self,
        req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<Option<bool>> {
        Some(Some(self.matches_request(req)))
    }

    async fn filter_for_method(
        &self,
        req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<bool> {
        Some(self.matches_request(req))
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, _state: &mut PathState<'_>) -> Option<bool> {
        Some(self.matches_request(req))
    }

    #[inline]
    async fn filter(&self, req: &mut Request, _state: &mut PathState<'_>) -> bool {
        self.matches_request(req)
    }
    #[inline]
    fn info(&self) -> FilterInfo {
        FilterInfo::Scheme(self.scheme.clone())
    }
}
impl Debug for SchemeFilter {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "scheme:{:?}", self.scheme)
    }
}

/// Filter by request uri host.
#[derive(Clone, PartialEq, Eq)]
pub struct HostFilter {
    /// Host to filter.
    pub host: String,
    /// Fallback filter result returned when the request URI has no host.
    pub fallback: bool,
}
impl HostFilter {
    /// Create a new `HostFilter`.
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            fallback: false,
        }
    }
    /// Sets the fallback filter result returned when the request URI has no host.
    #[must_use]
    pub fn fallback(mut self, fallback: bool) -> Self {
        self.fallback = fallback;
        self
    }

    /// Sets the fallback filter result returned when the request URI has no host.
    #[deprecated(since = "0.94.0", note = "use `HostFilter::fallback` instead")]
    #[must_use]
    pub fn lack(self, lack: bool) -> Self {
        self.fallback(lack)
    }
}

/// Split an authority into its host and optional port.
///
/// Handles bracketed IPv6 literals such as `[::1]` and `[::1]:8080` correctly; a
/// naive `rsplit_once(':')` would split inside the address.
fn split_host_port(authority: &str) -> (&str, Option<&str>) {
    if authority.starts_with('[') {
        // IPv6 literal: the host ends at the closing bracket.
        if let Some(close) = authority.find(']') {
            let host = &authority[..=close];
            let port = authority[close + 1..]
                .strip_prefix(':')
                .filter(|p| !p.is_empty());
            return (host, port);
        }
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    }
}

impl HostFilter {
    #[inline]
    pub(crate) fn request_host(req: &Request) -> Option<&str> {
        // On HTTP/1 without the `fix-http1-request-uri` feature, the URI has no authority,
        // so fall back to the `Host` header. See https://github.com/hyperium/hyper/issues/1310
        #[cfg(feature = "fix-http1-request-uri")]
        let host = req.uri().authority().map(|a| a.as_str());
        #[cfg(not(feature = "fix-http1-request-uri"))]
        let host = req.uri().authority().map(|a| a.as_str()).or_else(|| {
            req.headers()
                .get(crate::http::header::HOST)
                .and_then(|h| h.to_str().ok())
        });
        host.map(|h| split_host_port(h).0)
    }

    pub(crate) fn lookup_key(req: &Request) -> Option<std::borrow::Cow<'_, str>> {
        Self::request_host(req).map(|host| {
            if host.bytes().any(|b| b.is_ascii_uppercase()) {
                std::borrow::Cow::Owned(host.to_ascii_lowercase())
            } else {
                std::borrow::Cow::Borrowed(host)
            }
        })
    }

    #[inline]
    fn matches_request(&self, req: &Request) -> bool {
        // Host names are case-insensitive (RFC 9110 section 4.2.3).
        Self::request_host(req)
            .map(|h| h.eq_ignore_ascii_case(&self.host))
            .unwrap_or(self.fallback)
    }
}

#[async_trait]
impl Filter for HostFilter {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_for_method_sync(
        &self,
        req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<Option<bool>> {
        Some(Some(self.matches_request(req)))
    }

    async fn filter_for_method(
        &self,
        req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<bool> {
        Some(self.matches_request(req))
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, _state: &mut PathState<'_>) -> Option<bool> {
        Some(self.matches_request(req))
    }

    #[inline]
    async fn filter(&self, req: &mut Request, _state: &mut PathState<'_>) -> bool {
        self.matches_request(req)
    }
    #[inline]
    fn info(&self) -> FilterInfo {
        FilterInfo::Host(self.host.clone())
    }
}
impl Debug for HostFilter {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "host:{:?}", self.host)
    }
}

/// Filter by request URI port.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PortFilter {
    /// Port to filter.
    pub port: u16,
    /// Fallback filter result returned when the request URI has no port.
    pub fallback: bool,
}

impl PortFilter {
    /// Create a new `PortFilter`.
    #[must_use]
    pub fn new(port: u16) -> Self {
        Self {
            port,
            fallback: false,
        }
    }
    /// Sets the fallback filter result returned when the request URI has no port.
    #[must_use]
    pub fn fallback(mut self, fallback: bool) -> Self {
        self.fallback = fallback;
        self
    }

    /// Sets the fallback filter result returned when the request URI has no port.
    #[deprecated(since = "0.94.0", note = "use `PortFilter::fallback` instead")]
    #[must_use]
    pub fn lack(self, lack: bool) -> Self {
        self.fallback(lack)
    }
}

impl PortFilter {
    #[inline]
    fn matches_request(&self, req: &Request) -> bool {
        // On HTTP/1 without the `fix-http1-request-uri` feature, the URI has no authority,
        // so fall back to the `Host` header. See https://github.com/hyperium/hyper/issues/1310
        #[cfg(feature = "fix-http1-request-uri")]
        let host = req.uri().authority().map(|a| a.as_str());
        #[cfg(not(feature = "fix-http1-request-uri"))]
        let host = req.uri().authority().map(|a| a.as_str()).or_else(|| {
            req.headers()
                .get(crate::http::header::HOST)
                .and_then(|h| h.to_str().ok())
        });
        host.and_then(|h| split_host_port(h).1)
            .and_then(|p| p.parse::<u16>().ok())
            .map(|p| p == self.port)
            .unwrap_or(self.fallback)
    }
}

#[async_trait]
impl Filter for PortFilter {
    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_for_method_sync(
        &self,
        req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<Option<bool>> {
        Some(Some(self.matches_request(req)))
    }

    async fn filter_for_method(
        &self,
        req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<bool> {
        Some(self.matches_request(req))
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, _state: &mut PathState<'_>) -> Option<bool> {
        Some(self.matches_request(req))
    }

    #[inline]
    async fn filter(&self, req: &mut Request, _state: &mut PathState<'_>) -> bool {
        self.matches_request(req)
    }
    #[inline]
    fn info(&self) -> FilterInfo {
        FilterInfo::Port(self.port)
    }
}
impl Debug for PortFilter {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "port:{:?}", self.port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_host_port_handles_ipv4_and_ipv6() {
        assert_eq!(split_host_port("example.com"), ("example.com", None));
        assert_eq!(
            split_host_port("example.com:8080"),
            ("example.com", Some("8080"))
        );
        // IPv6 literals must not be split inside the address.
        assert_eq!(split_host_port("[::1]"), ("[::1]", None));
        assert_eq!(split_host_port("[::1]:8080"), ("[::1]", Some("8080")));
        assert_eq!(
            split_host_port("[2001:db8::1]:443"),
            ("[2001:db8::1]", Some("443"))
        );
    }

    #[tokio::test]
    async fn fallback_sets_scheme_filter_result_when_scheme_is_absent() {
        let mut req = Request::new();
        let mut state = PathState::from_owned_path(req.uri().path().to_owned());

        assert!(
            SchemeFilter::new(Scheme::HTTPS)
                .fallback(true)
                .filter(&mut req, &mut state)
                .await
        );
    }

    #[tokio::test]
    async fn fallback_sets_host_filter_result_when_host_is_absent() {
        let mut req = Request::new();
        let mut state = PathState::from_owned_path(req.uri().path().to_owned());

        assert!(
            HostFilter::new("example.com")
                .fallback(true)
                .filter(&mut req, &mut state)
                .await
        );
    }

    #[tokio::test]
    async fn host_filter_ignores_ascii_case() {
        for (configured, requested, expected) in [
            ("admin.example.com", "http://admin.example.com/", true),
            ("admin.example.com", "http://Admin.Example.COM/", true),
            ("Admin.Example.com", "http://admin.example.com:8080/", true),
            ("admin.example.com", "http://admin.example.org/", false),
            ("admin.example.com", "http://xadmin.example.com/", false),
        ] {
            let mut req = Request::new();
            *req.uri_mut() = requested.parse().unwrap();
            let mut state = PathState::from_owned_path(req.uri().path().to_owned());
            assert_eq!(
                HostFilter::new(configured)
                    .filter(&mut req, &mut state)
                    .await,
                expected,
                "{configured} {requested}"
            );
        }
    }

    #[tokio::test]
    async fn fallback_sets_port_filter_result_when_port_is_absent() {
        let mut req = Request::new();
        let mut state = PathState::from_owned_path(req.uri().path().to_owned());

        assert!(
            PortFilter::new(443)
                .fallback(true)
                .filter(&mut req, &mut state)
                .await
        );
    }

    #[tokio::test]
    async fn scheme_filter_uses_connection_scheme_over_absolute_form_uri() {
        use crate::http::ReqBody;

        let hyper_req = hyper::Request::builder()
            .uri("https://example.com/admin")
            .header("host", "example.com")
            .body(ReqBody::None)
            .unwrap();
        let mut req = Request::from_hyper(hyper_req, Scheme::HTTP);
        let mut state = PathState::from_owned_path(req.uri().path().to_owned());

        assert!(
            !SchemeFilter::new(Scheme::HTTPS)
                .filter(&mut req, &mut state)
                .await
        );
        assert!(
            SchemeFilter::new(Scheme::HTTP)
                .filter(&mut req, &mut state)
                .await
        );
    }
}
