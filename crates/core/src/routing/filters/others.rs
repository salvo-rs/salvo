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
    pub(crate) fn matches_request(&self, req: &Request) -> bool {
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

pub(crate) enum HostLookup<'a> {
    Present(std::borrow::Cow<'a, str>),
    Absent,
    Invalid,
}

enum RequestAuthority<'a> {
    Borrowed(&'a crate::http::uri::Authority),
    #[cfg(not(feature = "fix-http1-request-uri"))]
    Parsed(crate::http::uri::Authority),
    Absent,
    Invalid,
}

fn request_authority(req: &Request) -> RequestAuthority<'_> {
    if let Some(authority) = req.uri().authority() {
        return if crate::http::request::is_valid_http_authority(authority) {
            RequestAuthority::Borrowed(authority)
        } else {
            RequestAuthority::Invalid
        };
    }
    // On HTTP/1 without the `fix-http1-request-uri` feature, the URI has no authority,
    // so fall back to the `Host` header. See https://github.com/hyperium/hyper/issues/1310
    #[cfg(not(feature = "fix-http1-request-uri"))]
    if let Some(raw) = req.headers().get(crate::http::header::HOST) {
        return if raw.is_empty() {
            RequestAuthority::Absent
        } else {
            match crate::http::request::parse_valid_host_header(raw) {
                Some(authority) => RequestAuthority::Parsed(authority),
                None => RequestAuthority::Invalid,
            }
        };
    }
    #[cfg(feature = "fix-http1-request-uri")]
    if req.has_pending_http1_host() {
        return if req.pending_http1_host_is_empty() {
            RequestAuthority::Absent
        } else {
            RequestAuthority::Invalid
        };
    }
    RequestAuthority::Absent
}

impl HostFilter {
    pub(crate) fn lookup_key(req: &Request) -> HostLookup<'_> {
        match request_authority(req) {
            RequestAuthority::Borrowed(authority) => {
                let host = authority.host();
                if host.bytes().any(|b| b.is_ascii_uppercase()) {
                    HostLookup::Present(std::borrow::Cow::Owned(host.to_ascii_lowercase()))
                } else {
                    HostLookup::Present(std::borrow::Cow::Borrowed(host))
                }
            }
            #[cfg(not(feature = "fix-http1-request-uri"))]
            RequestAuthority::Parsed(authority) => HostLookup::Present(std::borrow::Cow::Owned(
                authority.host().to_ascii_lowercase(),
            )),
            RequestAuthority::Absent => HostLookup::Absent,
            RequestAuthority::Invalid => HostLookup::Invalid,
        }
    }

    #[inline]
    fn matches_request(&self, req: &Request) -> bool {
        // Host names are case-insensitive (RFC 9110 section 4.2.3).
        match request_authority(req) {
            RequestAuthority::Borrowed(authority) => {
                authority.host().eq_ignore_ascii_case(&self.host)
            }
            #[cfg(not(feature = "fix-http1-request-uri"))]
            RequestAuthority::Parsed(authority) => {
                authority.host().eq_ignore_ascii_case(&self.host)
            }
            RequestAuthority::Absent => self.fallback,
            RequestAuthority::Invalid => false,
        }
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
    pub(crate) fn matches_request(&self, req: &Request) -> bool {
        match request_authority(req) {
            RequestAuthority::Borrowed(authority) => authority
                .port_u16()
                .map(|p| p == self.port)
                .unwrap_or(self.fallback),
            #[cfg(not(feature = "fix-http1-request-uri"))]
            RequestAuthority::Parsed(authority) => authority
                .port_u16()
                .map(|p| p == self.port)
                .unwrap_or(self.fallback),
            RequestAuthority::Absent => self.fallback,
            RequestAuthority::Invalid => false,
        }
    }
}

#[async_trait]
impl Filter for PortFilter {
    #[inline]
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

    #[tokio::test]
    async fn host_and_port_filters_handle_ipv6_and_reject_userinfo() {
        for (uri, expected_host, expected_port) in [
            ("http://example.com/", Some("example.com"), None),
            ("http://example.com:8080/", Some("example.com"), Some(8080)),
            ("http://[::1]/", Some("[::1]"), None),
            ("http://[::1]:8080/", Some("[::1]"), Some(8080)),
            (
                "https://[2001:db8::1]:443/",
                Some("[2001:db8::1]"),
                Some(443),
            ),
            ("http://admin.internal:x@evil.com/secret", None, None),
            (
                "http://admin.internal:8080@evil.com:9090/secret",
                None,
                None,
            ),
            ("http://user@[::1]:8080/", None, None),
        ] {
            let mut req = Request::new();
            *req.uri_mut() = uri.parse().unwrap();
            let mut state = PathState::from_owned_path(req.uri().path().to_owned());

            if let Some(host) = expected_host {
                assert!(
                    HostFilter::new(host).filter(&mut req, &mut state).await,
                    "expected host {host} to match {uri}"
                );
            } else {
                for candidate in ["admin.internal", "evil.com", "[::1]"] {
                    assert!(
                        !HostFilter::new(candidate)
                            .fallback(true)
                            .filter(&mut req, &mut state)
                            .await,
                        "userinfo URI {uri} must not match host {candidate} or fallback"
                    );
                }
            }

            if let Some(port) = expected_port {
                assert!(
                    PortFilter::new(port).filter(&mut req, &mut state).await,
                    "expected port {port} to match {uri}"
                );
            } else if expected_host.is_none() {
                for port in [80, 443, 8080, 9090] {
                    assert!(
                        !PortFilter::new(port)
                            .fallback(true)
                            .filter(&mut req, &mut state)
                            .await,
                        "userinfo URI {uri} must not match port {port} or fallback"
                    );
                }
            }
        }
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

    #[tokio::test]
    async fn overflowing_or_empty_colon_ports_do_not_match_host_or_port_fallback() {
        use crate::http::ReqBody;

        // 1. Explicit URI authorities with overflowing u16 ports or empty colon `:`.
        for bad_uri in [
            "http://example.com:65536/",
            "http://example.com:99999/",
            "http://example.com:00000099999/",
            "http://example.com:/",
            "http://example.com:+8080/",
            "http://[::1]:65536/",
            "http://[::1]:99999/",
            "http://[::1]:/",
        ] {
            let mut req = Request::new();
            *req.uri_mut() = bad_uri.parse().unwrap();
            let mut state = PathState::from_owned_path(req.uri().path().to_owned());

            assert!(
                !PortFilter::new(8080)
                    .fallback(true)
                    .filter(&mut req, &mut state)
                    .await,
                "invalid port in {bad_uri} must not trigger PortFilter::fallback(true)"
            );
            for host in ["example.com", "[::1]"] {
                assert!(
                    !HostFilter::new(host)
                        .fallback(true)
                        .filter(&mut req, &mut state)
                        .await,
                    "invalid port in {bad_uri} must not match HostFilter({host}) or fallback"
                );
            }
        }

        // 2. Origin-form HTTP/1 requests carrying malformed `Host` ports.
        for bad_host in [
            "example.com:65536",
            "example.com:99999",
            "example.com:00000099999",
            "example.com:",
            "example.com:+8080",
            "[::1]:65536",
            "[::1]:99999",
            "[::1]:",
        ] {
            let hyper_req = hyper::Request::builder()
                .uri("/check")
                .header(crate::http::header::HOST, bad_host)
                .body(ReqBody::None)
                .unwrap();
            let mut req = Request::from_hyper(hyper_req, Scheme::HTTP);
            #[cfg(feature = "fix-http1-request-uri")]
            req.defer_http1_uri_fix();
            let mut state = PathState::from_owned_path(req.uri().path().to_owned());

            assert!(
                !PortFilter::new(8080)
                    .fallback(true)
                    .filter(&mut req, &mut state)
                    .await,
                "invalid Host {bad_host} must not trigger PortFilter::fallback(true)"
            );
            for host in ["example.com", "[::1]"] {
                assert!(
                    !HostFilter::new(host)
                        .fallback(true)
                        .filter(&mut req, &mut state)
                        .await,
                    "invalid Host {bad_host} must not match HostFilter({host}) or fallback"
                );
            }
        }

        // 3. Valid portless authority still honors `PortFilter::fallback(true)`.
        let mut valid_portless = Request::new();
        *valid_portless.uri_mut() = "http://example.com/".parse().unwrap();
        let mut state = PathState::from_owned_path("/".to_owned());
        assert!(
            PortFilter::new(8080)
                .fallback(true)
                .filter(&mut valid_portless, &mut state)
                .await
        );
        assert!(
            !PortFilter::new(8080)
                .fallback(false)
                .filter(&mut valid_portless, &mut state)
                .await
        );
    }
}
