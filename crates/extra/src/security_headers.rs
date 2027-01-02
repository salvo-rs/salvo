//! Browser security response headers middleware.
//!
//! [`SecurityHeaders`] attaches safe, modern HTTP security response headers out of the box
//! while remaining non-breaking for existing HTML/JSON applications.
//!
//! # Default Headers
//!
//! | Header | Default Value | Notes |
//! |--------|---------------|-------|
//! | `X-Content-Type-Options` | `nosniff` | Prevents MIME-sniffing attacks |
//! | `X-Frame-Options` | `DENY` | Prevents clickjacking via `<frame>` / `<iframe>` |
//! | `Referrer-Policy` | `strict-origin-when-cross-origin` | Avoids leaking full paths cross-origin |
//! | `Cross-Origin-Opener-Policy` | `same-origin` | Isolates top-level browsing context |
//! | `Strict-Transport-Security` | `max-age=31536000; includeSubDomains` | Emitted **only** on HTTPS requests (RFC 6797 §7.2) |
//!
//! # Optional Opt-In Headers
//!
//! Headers that depend on application-specific asset/framing/embedding requirements are
//! disabled by default and can be opted into fluently:
//!
//! - `Content-Security-Policy` via [`SecurityHeaders::content_security_policy`] /
//!   [`SecurityHeaders::try_content_security_policy`]
//! - `Permissions-Policy` via [`SecurityHeaders::permissions_policy`] /
//!   [`SecurityHeaders::try_permissions_policy`]
//! - `Cross-Origin-Resource-Policy` via [`SecurityHeaders::cross_origin_resource_policy`] /
//!   [`SecurityHeaders::try_cross_origin_resource_policy`]
//!
//! # Route Overrides & Reverse Proxies
//!
//! [`SecurityHeaders`] executes downstream handlers first (`ctrl.call_next(...)`) before
//! inspecting [`Request::scheme`] and populating response headers:
//!
//! - By default (`overwrite = false`), any header already set by a downstream route or middleware
//!   is preserved. Call [`SecurityHeaders::overwrite(true)`](SecurityHeaders::overwrite) to force
//!   replacement.
//! - Because [`Request::scheme`] is checked after downstream middleware runs, composing
//!   [`SecurityHeaders`] with [`TrustedProxies`](crate::trusted_proxies::TrustedProxies) emits
//!   `Strict-Transport-Security` when a validated TLS-terminating reverse proxy forwards `https`,
//!   while omitting it on plaintext HTTP requests (as required by RFC 6797 §7.2).
//!
//! # Example
//!
//! ```no_run
//! use salvo_core::prelude::*;
//! use salvo_extra::security_headers::SecurityHeaders;
//!
//! #[handler]
//! async fn index() -> &'static str {
//!     "hello"
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let headers = SecurityHeaders::new()
//!     .same_origin_frame_options()
//!     .try_content_security_policy("default-src 'self'")?
//!     .try_permissions_policy("camera=(), microphone=(), geolocation=()")?
//!     .try_cross_origin_resource_policy("same-origin")?;
//!
//! let router = Router::new().hoop(headers).get(index);
//! # let _ = router;
//! # Ok(())
//! # }
//! ```

use salvo_core::http::header::{
    CONTENT_SECURITY_POLICY, Entry, HeaderMap, HeaderName, HeaderValue, InvalidHeaderValue,
    REFERRER_POLICY, STRICT_TRANSPORT_SECURITY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use salvo_core::http::uri::Scheme;
use salvo_core::http::{Request, Response};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

/// `Cross-Origin-Opener-Policy` response header name.
pub const CROSS_ORIGIN_OPENER_POLICY: HeaderName =
    HeaderName::from_static("cross-origin-opener-policy");

/// `Permissions-Policy` response header name.
pub const PERMISSIONS_POLICY: HeaderName = HeaderName::from_static("permissions-policy");

/// `Cross-Origin-Resource-Policy` response header name.
pub const CROSS_ORIGIN_RESOURCE_POLICY: HeaderName =
    HeaderName::from_static("cross-origin-resource-policy");

const NOSNIFF_VALUE: HeaderValue = HeaderValue::from_static("nosniff");

/// Middleware that attaches browser security response headers.
///
/// See the [module-level documentation](self) for default headers, RFC 6797 HSTS
/// behavior, and configuration examples.
#[derive(Clone, Debug)]
pub struct SecurityHeaders {
    content_type_options: Option<HeaderValue>,
    frame_options: Option<HeaderValue>,
    referrer_policy: Option<HeaderValue>,
    cross_origin_opener_policy: Option<HeaderValue>,
    hsts: Option<HeaderValue>,
    content_security_policy: Option<HeaderValue>,
    permissions_policy: Option<HeaderValue>,
    cross_origin_resource_policy: Option<HeaderValue>,
    overwrite: bool,
}

impl Default for SecurityHeaders {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl SecurityHeaders {
    /// Creates a new [`SecurityHeaders`] middleware with safe, modern defaults:
    ///
    /// - `X-Content-Type-Options: nosniff`
    /// - `X-Frame-Options: DENY`
    /// - `Referrer-Policy: strict-origin-when-cross-origin`
    /// - `Cross-Origin-Opener-Policy: same-origin`
    /// - `Strict-Transport-Security: max-age=31536000; includeSubDomains` (HTTPS only)
    /// - `overwrite`: `false`
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            content_type_options: Some(NOSNIFF_VALUE),
            frame_options: Some(HeaderValue::from_static("DENY")),
            referrer_policy: Some(HeaderValue::from_static("strict-origin-when-cross-origin")),
            cross_origin_opener_policy: Some(HeaderValue::from_static("same-origin")),
            hsts: Some(HeaderValue::from_static(
                "max-age=31536000; includeSubDomains",
            )),
            content_security_policy: None,
            permissions_policy: None,
            cross_origin_resource_policy: None,
            overwrite: false,
        }
    }

    /// Controls whether configured headers overwrite headers already present on [`Response`].
    ///
    /// Defaults to `false`, preserving route-specific header overrides set by downstream
    /// handlers. When `true`, configured headers replace any existing response headers
    /// of the same name.
    #[inline]
    #[must_use]
    pub fn overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }

    /// Enables (`true`) or disables (`false`) `X-Content-Type-Options: nosniff`.
    #[inline]
    #[must_use]
    pub fn content_type_options(mut self, enabled: bool) -> Self {
        self.content_type_options = enabled.then_some(NOSNIFF_VALUE);
        self
    }

    /// Disables the `X-Content-Type-Options` header.
    #[inline]
    #[must_use]
    pub fn disable_content_type_options(mut self) -> Self {
        self.content_type_options = None;
        self
    }

    /// Sets a custom `X-Frame-Options` header value.
    #[inline]
    #[must_use]
    pub fn frame_options(mut self, value: HeaderValue) -> Self {
        self.frame_options = Some(value);
        self
    }

    /// Parses and sets a custom `X-Frame-Options` header value.
    #[inline]
    pub fn try_frame_options(mut self, value: &str) -> Result<Self, InvalidHeaderValue> {
        self.frame_options = Some(HeaderValue::from_str(value)?);
        Ok(self)
    }

    /// Sets `X-Frame-Options: SAMEORIGIN`.
    #[inline]
    #[must_use]
    pub fn same_origin_frame_options(mut self) -> Self {
        self.frame_options = Some(HeaderValue::from_static("SAMEORIGIN"));
        self
    }

    /// Disables the `X-Frame-Options` header.
    #[inline]
    #[must_use]
    pub fn disable_frame_options(mut self) -> Self {
        self.frame_options = None;
        self
    }

    /// Sets a custom `Referrer-Policy` header value.
    #[inline]
    #[must_use]
    pub fn referrer_policy(mut self, value: HeaderValue) -> Self {
        self.referrer_policy = Some(value);
        self
    }

    /// Parses and sets a custom `Referrer-Policy` header value.
    #[inline]
    pub fn try_referrer_policy(mut self, value: &str) -> Result<Self, InvalidHeaderValue> {
        self.referrer_policy = Some(HeaderValue::from_str(value)?);
        Ok(self)
    }

    /// Disables the `Referrer-Policy` header.
    #[inline]
    #[must_use]
    pub fn disable_referrer_policy(mut self) -> Self {
        self.referrer_policy = None;
        self
    }

    /// Sets a custom `Cross-Origin-Opener-Policy` header value.
    #[inline]
    #[must_use]
    pub fn cross_origin_opener_policy(mut self, value: HeaderValue) -> Self {
        self.cross_origin_opener_policy = Some(value);
        self
    }

    /// Parses and sets a custom `Cross-Origin-Opener-Policy` header value.
    #[inline]
    pub fn try_cross_origin_opener_policy(
        mut self,
        value: &str,
    ) -> Result<Self, InvalidHeaderValue> {
        self.cross_origin_opener_policy = Some(HeaderValue::from_str(value)?);
        Ok(self)
    }

    /// Disables the `Cross-Origin-Opener-Policy` header.
    #[inline]
    #[must_use]
    pub fn disable_cross_origin_opener_policy(mut self) -> Self {
        self.cross_origin_opener_policy = None;
        self
    }

    /// Sets a custom `Strict-Transport-Security` header value (emitted on HTTPS requests only).
    #[inline]
    #[must_use]
    pub fn hsts(mut self, value: HeaderValue) -> Self {
        self.hsts = Some(value);
        self
    }

    /// Parses and sets a custom `Strict-Transport-Security` header value (emitted on HTTPS
    /// requests only).
    #[inline]
    pub fn try_hsts(mut self, value: &str) -> Result<Self, InvalidHeaderValue> {
        self.hsts = Some(HeaderValue::from_str(value)?);
        Ok(self)
    }

    /// Configures `Strict-Transport-Security` from `max_age_secs`, `include_subdomains`,
    /// and `preload` directives (emitted on HTTPS requests only, per RFC 6797 §7.2).
    #[inline]
    #[must_use]
    pub fn hsts_max_age(
        mut self,
        max_age_secs: u64,
        include_subdomains: bool,
        preload: bool,
    ) -> Self {
        let mut directive = format!("max-age={max_age_secs}");
        if include_subdomains {
            directive.push_str("; includeSubDomains");
        }
        if preload {
            directive.push_str("; preload");
        }
        if let Ok(value) = HeaderValue::try_from(directive) {
            self.hsts = Some(value);
        }
        self
    }

    /// Disables the `Strict-Transport-Security` header.
    #[inline]
    #[must_use]
    pub fn disable_hsts(mut self) -> Self {
        self.hsts = None;
        self
    }

    /// Enables and sets the `Content-Security-Policy` header.
    #[inline]
    #[must_use]
    pub fn content_security_policy(mut self, value: HeaderValue) -> Self {
        self.content_security_policy = Some(value);
        self
    }

    /// Parses, enables, and sets the `Content-Security-Policy` header.
    #[inline]
    pub fn try_content_security_policy(mut self, value: &str) -> Result<Self, InvalidHeaderValue> {
        self.content_security_policy = Some(HeaderValue::from_str(value)?);
        Ok(self)
    }

    /// Disables the `Content-Security-Policy` header.
    #[inline]
    #[must_use]
    pub fn disable_content_security_policy(mut self) -> Self {
        self.content_security_policy = None;
        self
    }

    /// Enables and sets the `Permissions-Policy` header.
    #[inline]
    #[must_use]
    pub fn permissions_policy(mut self, value: HeaderValue) -> Self {
        self.permissions_policy = Some(value);
        self
    }

    /// Parses, enables, and sets the `Permissions-Policy` header.
    #[inline]
    pub fn try_permissions_policy(mut self, value: &str) -> Result<Self, InvalidHeaderValue> {
        self.permissions_policy = Some(HeaderValue::from_str(value)?);
        Ok(self)
    }

    /// Disables the `Permissions-Policy` header.
    #[inline]
    #[must_use]
    pub fn disable_permissions_policy(mut self) -> Self {
        self.permissions_policy = None;
        self
    }

    /// Enables and sets the `Cross-Origin-Resource-Policy` header.
    #[inline]
    #[must_use]
    pub fn cross_origin_resource_policy(mut self, value: HeaderValue) -> Self {
        self.cross_origin_resource_policy = Some(value);
        self
    }

    /// Parses, enables, and sets the `Cross-Origin-Resource-Policy` header.
    #[inline]
    pub fn try_cross_origin_resource_policy(
        mut self,
        value: &str,
    ) -> Result<Self, InvalidHeaderValue> {
        self.cross_origin_resource_policy = Some(HeaderValue::from_str(value)?);
        Ok(self)
    }

    /// Disables the `Cross-Origin-Resource-Policy` header.
    #[inline]
    #[must_use]
    pub fn disable_cross_origin_resource_policy(mut self) -> Self {
        self.cross_origin_resource_policy = None;
        self
    }
}

#[inline]
fn apply_header(headers: &mut HeaderMap, name: HeaderName, value: &HeaderValue, overwrite: bool) {
    if overwrite {
        headers.insert(name, value.clone());
    } else if let Entry::Vacant(entry) = headers.entry(name) {
        entry.insert(value.clone());
    }
}

#[async_trait]
impl Handler for SecurityHeaders {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        ctrl.call_next(req, depot, res).await;

        let is_https = req.scheme() == &Scheme::HTTPS;
        let headers = res.headers_mut();
        let overwrite = self.overwrite;

        if let Some(ref value) = self.content_type_options {
            apply_header(headers, X_CONTENT_TYPE_OPTIONS, value, overwrite);
        }
        if let Some(ref value) = self.frame_options {
            apply_header(headers, X_FRAME_OPTIONS, value, overwrite);
        }
        if let Some(ref value) = self.referrer_policy {
            apply_header(headers, REFERRER_POLICY, value, overwrite);
        }
        if let Some(ref value) = self.cross_origin_opener_policy {
            apply_header(headers, CROSS_ORIGIN_OPENER_POLICY, value, overwrite);
        }
        // RFC 6797 §7.2: An HTTP host MUST NOT include the STS header field in HTTP
        // responses conveyed over non-secure transport.
        if is_https && let Some(ref value) = self.hsts {
            apply_header(headers, STRICT_TRANSPORT_SECURITY, value, overwrite);
        }
        if let Some(ref value) = self.content_security_policy {
            apply_header(headers, CONTENT_SECURITY_POLICY, value, overwrite);
        }
        if let Some(ref value) = self.permissions_policy {
            apply_header(headers, PERMISSIONS_POLICY, value, overwrite);
        }
        if let Some(ref value) = self.cross_origin_resource_policy {
            apply_header(headers, CROSS_ORIGIN_RESOURCE_POLICY, value, overwrite);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use salvo_core::conn::{ConnCtrl, SocketAddr};
    use salvo_core::http::ReqBody;
    use salvo_core::hyper::service::Service as _;
    use salvo_core::prelude::*;
    use salvo_core::test::TestClient;

    use super::*;
    use crate::trusted_proxies::TrustedProxies;

    #[handler]
    async fn ok_handler() -> &'static str {
        "ok"
    }

    fn socket_v4(ip: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::IPv4(SocketAddrV4::new(Ipv4Addr::from(ip), port))
    }

    #[tokio::test]
    async fn default_headers_omit_hsts_on_http_and_include_hsts_on_https() {
        let service = Service::new(
            Router::new()
                .hoop(SecurityHeaders::default())
                .get(ok_handler),
        );

        // 1. Plain HTTP must NOT emit Strict-Transport-Security (RFC 6797 §7.2).
        let http_res = TestClient::get("http://example.com/").send(&service).await;
        assert_eq!(http_res.status_code, Some(StatusCode::OK));
        assert_eq!(
            http_res.headers().get(X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff"))
        );
        assert_eq!(
            http_res.headers().get(X_FRAME_OPTIONS),
            Some(&HeaderValue::from_static("DENY"))
        );
        assert_eq!(
            http_res.headers().get(REFERRER_POLICY),
            Some(&HeaderValue::from_static("strict-origin-when-cross-origin"))
        );
        assert_eq!(
            http_res.headers().get(CROSS_ORIGIN_OPENER_POLICY),
            Some(&HeaderValue::from_static("same-origin"))
        );
        assert!(!http_res.headers().contains_key(STRICT_TRANSPORT_SECURITY));
        assert!(!http_res.headers().contains_key(CONTENT_SECURITY_POLICY));
        assert!(!http_res.headers().contains_key(PERMISSIONS_POLICY));
        assert!(
            !http_res
                .headers()
                .contains_key(CROSS_ORIGIN_RESOURCE_POLICY)
        );

        // 2. HTTPS emits Strict-Transport-Security alongside the default headers.
        let https_res = TestClient::get("https://example.com/").send(&service).await;
        assert_eq!(https_res.status_code, Some(StatusCode::OK));
        assert_eq!(
            https_res.headers().get(X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff"))
        );
        assert_eq!(
            https_res.headers().get(X_FRAME_OPTIONS),
            Some(&HeaderValue::from_static("DENY"))
        );
        assert_eq!(
            https_res.headers().get(REFERRER_POLICY),
            Some(&HeaderValue::from_static("strict-origin-when-cross-origin"))
        );
        assert_eq!(
            https_res.headers().get(CROSS_ORIGIN_OPENER_POLICY),
            Some(&HeaderValue::from_static("same-origin"))
        );
        assert_eq!(
            https_res.headers().get(STRICT_TRANSPORT_SECURITY),
            Some(&HeaderValue::from_static(
                "max-age=31536000; includeSubDomains"
            ))
        );
    }

    #[tokio::test]
    async fn composes_with_trusted_proxies_and_rejects_untrusted_scheme_spoofing() {
        // Verify both hoop orderings (`TrustedProxies` -> `SecurityHeaders` and
        // `SecurityHeaders` -> `TrustedProxies`) since `SecurityHeaders` checks
        // `req.scheme()` after `ctrl.call_next(...)` runs.
        let services = [
            Service::new(Router::new().get(ok_handler))
                .hoop(TrustedProxies::new().trust_loopback())
                .hoop(SecurityHeaders::new()),
            Service::new(Router::new().get(ok_handler))
                .hoop(SecurityHeaders::new())
                .hoop(TrustedProxies::new().trust_loopback()),
        ];

        for service in &services {
            // Trusted reverse proxy forwarding HTTPS -> HSTS is emitted.
            let trusted_handler = service.hyper_handler(
                socket_v4([127, 0, 0, 1], 8080),
                socket_v4([127, 0, 0, 1], 50000),
                Scheme::HTTP,
                None,
                ConnCtrl::new(),
                None,
            );
            let https_req = salvo_core::hyper::Request::builder()
                .uri("/")
                .header("x-forwarded-for", "203.0.113.10")
                .header("x-forwarded-proto", "https")
                .body(ReqBody::None)
                .unwrap();
            let https_resp = trusted_handler.call(https_req).await.unwrap();
            assert_eq!(https_resp.status(), StatusCode::OK);
            assert_eq!(
                https_resp.headers().get(STRICT_TRANSPORT_SECURITY),
                Some(&HeaderValue::from_static(
                    "max-age=31536000; includeSubDomains"
                ))
            );

            // Trusted reverse proxy forwarding plain HTTP -> HSTS is NOT emitted.
            let http_req = salvo_core::hyper::Request::builder()
                .uri("/")
                .header("x-forwarded-for", "203.0.113.10")
                .header("x-forwarded-proto", "http")
                .body(ReqBody::None)
                .unwrap();
            let http_resp = trusted_handler.call(http_req).await.unwrap();
            assert_eq!(http_resp.status(), StatusCode::OK);
            assert!(!http_resp.headers().contains_key(STRICT_TRANSPORT_SECURITY));

            // Untrusted direct client spoofing X-Forwarded-Proto: https -> HSTS is NOT emitted.
            let untrusted_handler = service.hyper_handler(
                socket_v4([0, 0, 0, 0], 8080),
                socket_v4([198, 51, 100, 99], 50001),
                Scheme::HTTP,
                None,
                ConnCtrl::new(),
                None,
            );
            let spoofed_req = salvo_core::hyper::Request::builder()
                .uri("/")
                .header("x-forwarded-for", "1.1.1.1")
                .header("x-forwarded-proto", "https")
                .body(ReqBody::None)
                .unwrap();
            let spoofed_resp = untrusted_handler.call(spoofed_req).await.unwrap();
            assert_eq!(spoofed_resp.status(), StatusCode::OK);
            assert!(
                !spoofed_resp
                    .headers()
                    .contains_key(STRICT_TRANSPORT_SECURITY)
            );
        }
    }

    #[tokio::test]
    async fn overwrite_false_preserves_route_headers_while_overwrite_true_replaces_them() {
        #[handler]
        async fn custom_route(res: &mut Response) {
            res.headers_mut()
                .insert(X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
            res.headers_mut()
                .insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
            res.headers_mut().insert(
                CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'self'; frame-ancestors 'self'"),
            );
            res.render("custom");
        }

        let base_mw = SecurityHeaders::new()
            .try_content_security_policy("default-src 'none'")
            .unwrap();

        // Default `overwrite(false)`: route-specific overrides win, unset headers are filled in.
        let preserve_service = Service::new(Router::new().hoop(base_mw.clone()).get(custom_route));
        let preserved = TestClient::get("https://example.com/")
            .send(&preserve_service)
            .await;
        assert_eq!(
            preserved.headers().get(X_FRAME_OPTIONS),
            Some(&HeaderValue::from_static("SAMEORIGIN"))
        );
        assert_eq!(
            preserved.headers().get(REFERRER_POLICY),
            Some(&HeaderValue::from_static("no-referrer"))
        );
        assert_eq!(
            preserved.headers().get(CONTENT_SECURITY_POLICY),
            Some(&HeaderValue::from_static(
                "default-src 'self'; frame-ancestors 'self'"
            ))
        );
        assert_eq!(
            preserved.headers().get(X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff"))
        );
        assert_eq!(
            preserved.headers().get(STRICT_TRANSPORT_SECURITY),
            Some(&HeaderValue::from_static(
                "max-age=31536000; includeSubDomains"
            ))
        );

        // `overwrite(true)`: middleware replaces existing headers unconditionally.
        let overwrite_service = Service::new(
            Router::new()
                .hoop(base_mw.overwrite(true))
                .get(custom_route),
        );
        let replaced = TestClient::get("https://example.com/")
            .send(&overwrite_service)
            .await;
        assert_eq!(
            replaced.headers().get(X_FRAME_OPTIONS),
            Some(&HeaderValue::from_static("DENY"))
        );
        assert_eq!(
            replaced.headers().get(REFERRER_POLICY),
            Some(&HeaderValue::from_static("strict-origin-when-cross-origin"))
        );
        assert_eq!(
            replaced.headers().get(CONTENT_SECURITY_POLICY),
            Some(&HeaderValue::from_static("default-src 'none'"))
        );
    }

    #[tokio::test]
    async fn custom_opt_in_policies_hsts_directives_disablers_and_validation() {
        let custom = SecurityHeaders::new()
            .same_origin_frame_options()
            .try_referrer_policy("same-origin")
            .unwrap()
            .try_cross_origin_opener_policy("same-origin-allow-popups")
            .unwrap()
            .hsts_max_age(63_072_000, true, true)
            .try_content_security_policy("default-src 'self'; object-src 'none'")
            .unwrap()
            .try_permissions_policy("camera=(), microphone=(), geolocation=()")
            .unwrap()
            .try_cross_origin_resource_policy("same-site")
            .unwrap();

        assert!(format!("{custom:?}").contains("SecurityHeaders"));

        let service = Service::new(Router::new().hoop(custom).get(ok_handler));
        let res = TestClient::get("https://example.com/").send(&service).await;
        assert_eq!(
            res.headers().get(X_FRAME_OPTIONS),
            Some(&HeaderValue::from_static("SAMEORIGIN"))
        );
        assert_eq!(
            res.headers().get(REFERRER_POLICY),
            Some(&HeaderValue::from_static("same-origin"))
        );
        assert_eq!(
            res.headers().get(CROSS_ORIGIN_OPENER_POLICY),
            Some(&HeaderValue::from_static("same-origin-allow-popups"))
        );
        assert_eq!(
            res.headers().get(STRICT_TRANSPORT_SECURITY),
            Some(&HeaderValue::from_static(
                "max-age=63072000; includeSubDomains; preload"
            ))
        );
        assert_eq!(
            res.headers().get(CONTENT_SECURITY_POLICY),
            Some(&HeaderValue::from_static(
                "default-src 'self'; object-src 'none'"
            ))
        );
        assert_eq!(
            res.headers().get(PERMISSIONS_POLICY),
            Some(&HeaderValue::from_static(
                "camera=(), microphone=(), geolocation=()"
            ))
        );
        assert_eq!(
            res.headers().get(CROSS_ORIGIN_RESOURCE_POLICY),
            Some(&HeaderValue::from_static("same-site"))
        );

        // `hsts_max_age` without subdomains or preload, plus explicit HeaderValue setters and
        // disablers.
        let minimal = SecurityHeaders::new()
            .content_type_options(false)
            .disable_frame_options()
            .disable_referrer_policy()
            .disable_cross_origin_opener_policy()
            .hsts_max_age(86_400, false, false)
            .content_security_policy(HeaderValue::from_static("default-src 'self'"))
            .disable_content_security_policy()
            .permissions_policy(HeaderValue::from_static("fullscreen=()"))
            .disable_permissions_policy()
            .cross_origin_resource_policy(HeaderValue::from_static("cross-origin"))
            .disable_cross_origin_resource_policy();

        let min_service = Service::new(Router::new().hoop(minimal.clone()).get(ok_handler));
        let min_res = TestClient::get("https://example.com/")
            .send(&min_service)
            .await;
        assert!(!min_res.headers().contains_key(X_CONTENT_TYPE_OPTIONS));
        assert!(!min_res.headers().contains_key(X_FRAME_OPTIONS));
        assert!(!min_res.headers().contains_key(REFERRER_POLICY));
        assert!(!min_res.headers().contains_key(CROSS_ORIGIN_OPENER_POLICY));
        assert!(!min_res.headers().contains_key(CONTENT_SECURITY_POLICY));
        assert!(!min_res.headers().contains_key(PERMISSIONS_POLICY));
        assert!(!min_res.headers().contains_key(CROSS_ORIGIN_RESOURCE_POLICY));
        assert_eq!(
            min_res.headers().get(STRICT_TRANSPORT_SECURITY),
            Some(&HeaderValue::from_static("max-age=86400"))
        );

        let no_hsts_service = Service::new(
            Router::new()
                .hoop(
                    minimal
                        .disable_content_type_options()
                        .disable_hsts()
                        .frame_options(HeaderValue::from_static("DENY"))
                        .referrer_policy(HeaderValue::from_static("origin"))
                        .cross_origin_opener_policy(HeaderValue::from_static("unsafe-none"))
                        .hsts(HeaderValue::from_static("max-age=100"))
                        .disable_hsts(),
                )
                .get(ok_handler),
        );
        let no_hsts_res = TestClient::get("https://example.com/")
            .send(&no_hsts_service)
            .await;
        assert!(
            !no_hsts_res
                .headers()
                .contains_key(STRICT_TRANSPORT_SECURITY)
        );
        assert_eq!(
            no_hsts_res.headers().get(X_FRAME_OPTIONS),
            Some(&HeaderValue::from_static("DENY"))
        );
        assert_eq!(
            no_hsts_res.headers().get(REFERRER_POLICY),
            Some(&HeaderValue::from_static("origin"))
        );
        assert_eq!(
            no_hsts_res.headers().get(CROSS_ORIGIN_OPENER_POLICY),
            Some(&HeaderValue::from_static("unsafe-none"))
        );

        // Fallible builders reject header injection / control characters cleanly.
        assert!(
            SecurityHeaders::new()
                .try_frame_options("DENY\r\nEvil: 1")
                .is_err()
        );
        assert!(
            SecurityHeaders::new()
                .try_referrer_policy("origin\n")
                .is_err()
        );
        assert!(
            SecurityHeaders::new()
                .try_cross_origin_opener_policy("same-origin\0")
                .is_err()
        );
        assert!(SecurityHeaders::new().try_hsts("max-age=1\r\n").is_err());
        assert!(
            SecurityHeaders::new()
                .try_content_security_policy("default-src\r\n")
                .is_err()
        );
        assert!(
            SecurityHeaders::new()
                .try_permissions_policy("camera=()\n")
                .is_err()
        );
        assert!(
            SecurityHeaders::new()
                .try_cross_origin_resource_policy("same-site\0")
                .is_err()
        );
    }
}
