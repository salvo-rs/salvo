//! Middleware force redirect to https.
//!
//! The force-https middleware can force all requests to use the HTTPS protocol.
//!
//! If this middleware is applied to the Router, the protocol will be forced to
//! convert only when the route is matched. If the page does not exist, it will
//! not be redirected.
//!
//! But the more common requirement is to expect any request to be
//! automatically redirected, even when the route fails to match and returns a
//! 404 error. At this time, the middleware can be added to the Service.
//! Regardless of whether the request is successfully matched by the route,
//! the middleware added to the Service will always be executed.
//!
//! Example:
//!
//! ```no_run
//! use salvo_core::prelude::*;
//! use salvo_core::conn::rustls::{Keycert, RustlsConfig};
//! use salvo_extra::force_https::ForceHttps;
//!
//! #[handler]
//! async fn hello() -> &'static str {
//!     "hello"
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let router = Router::new().get(hello);
//!     let service =
//!         Service::new(router).hoop(ForceHttps::new().canonical_host("localhost").https_port(5443));
//!
//!     let config = RustlsConfig::new(
//!         Keycert::new()
//!             .cert(include_bytes!("../../core/certs/cert.pem").as_ref())
//!             .key(include_bytes!("../../core/certs/key.pem").as_ref()),
//!     );
//!     let acceptor = TcpListener::new("0.0.0.0:5443")
//!         .rustls(config)
//!         .join(TcpListener::new("0.0.0.0:8698"))
//!         .bind()
//!         .await;
//!     Server::new(acceptor).serve(service).await;
//! }
//! ```
use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter};
use std::sync::atomic::{AtomicBool, Ordering};

use salvo_core::handler::Skipper;
use salvo_core::http::header;
use salvo_core::http::uri::{Scheme, Uri};
use salvo_core::http::{Request, ResBody, Response, StatusCode};
use salvo_core::writing::Redirect;
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

/// Middleware that redirects HTTP requests to their HTTPS equivalent.
///
/// Uses [`Request::scheme`], which servers obtain from the connection rather than
/// the request URI or forwarded headers. Applications behind a TLS-terminating
/// proxy must validate the proxy before overriding the scheme with trusted
/// middleware, or use a [`skipper`](Self::skipper) for that deployment policy.
#[derive(Default)]
pub struct ForceHttps {
    https_port: Option<u16>,
    canonical_host: Option<String>,
    trust_host_header: bool,
    fail_closed: bool,
    skipper: Option<Box<dyn Skipper>>,
    no_op_warned: AtomicBool,
}

impl Debug for ForceHttps {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForceHttps")
            .field("https_port", &self.https_port)
            .field("canonical_host", &self.canonical_host)
            .field("trust_host_header", &self.trust_host_header)
            .field("fail_closed", &self.fail_closed)
            .finish()
    }
}

impl ForceHttps {
    /// Creates a new `ForceHttps` middleware.
    #[must_use]
    pub fn new() -> Self {
        Default::default()
    }

    /// Specify https port.
    #[must_use]
    pub fn https_port(self, port: u16) -> Self {
        Self {
            https_port: Some(port),
            ..self
        }
    }

    /// Specify the public host used in redirect locations.
    #[must_use]
    pub fn canonical_host(self, host: impl Into<String>) -> Self {
        Self {
            canonical_host: Some(host.into()),
            ..self
        }
    }

    /// Trust the request `Host`/`:authority` value when building redirect locations.
    ///
    /// Prefer [`ForceHttps::canonical_host`] for public services. Enable this
    /// only when a trusted proxy or edge layer validates and overwrites host
    /// headers before requests reach the application.
    #[must_use]
    pub fn trust_host_header(self, trust: bool) -> Self {
        Self {
            trust_host_header: trust,
            ..self
        }
    }

    /// Reject non-HTTPS requests with `400 Bad Request` instead of passing them through
    /// over plaintext HTTP when neither [`Self::canonical_host`] nor
    /// [`Self::trust_host_header`] provides a redirect host.
    #[must_use]
    pub fn fail_closed(self, fail_closed: bool) -> Self {
        Self {
            fail_closed,
            ..self
        }
    }

    /// Uses a closure to determine if a request should be redirect.
    #[must_use]
    pub fn skipper(self, skipper: impl Skipper) -> Self {
        Self {
            skipper: Some(Box::new(skipper)),
            ..self
        }
    }
}

#[async_trait]
impl Handler for ForceHttps {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        if req.scheme() == &Scheme::HTTPS
            || self
                .skipper
                .as_ref()
                .map(|skipper| skipper.skipped(req, depot))
                .unwrap_or(false)
        {
            return;
        }
        let fail_bad_request = |res: &mut Response, ctrl: &mut FlowCtrl| {
            res.body(ResBody::None);
            res.status_code(StatusCode::BAD_REQUEST);
            ctrl.skip_rest();
        };

        let redirect_base_host = if let Some(host) = self.canonical_host.as_deref() {
            if !is_valid_redirect_authority(host) {
                fail_bad_request(res, ctrl);
                return;
            }
            Some(Cow::Borrowed(host))
        } else if self.trust_host_header {
            let mut host_headers = req.headers().get_all(header::HOST).iter();
            let first_host = host_headers.next();
            if first_host.is_some() && host_headers.next().is_some() {
                fail_bad_request(res, ctrl);
                return;
            }
            // Prefer the wire `Host` header captured before transport ingress reconciled
            // an HTTP/1.1 absolute-form request target (`GET http://evil.example/ HTTP/1.1`),
            // then the current `Host` header, falling back to `:authority` only when no
            // `Host` header is present (HTTP/2+ deployments).
            if let Some(orig) = req.original_host() {
                let Ok(host_str) = orig.to_str() else {
                    fail_bad_request(res, ctrl);
                    return;
                };
                if !is_valid_redirect_authority(host_str) {
                    fail_bad_request(res, ctrl);
                    return;
                }
                Some(Cow::Owned(host_str.to_owned()))
            } else if let Some(host_val) = first_host {
                let Ok(host_str) = host_val.to_str() else {
                    fail_bad_request(res, ctrl);
                    return;
                };
                if !is_valid_redirect_authority(host_str) {
                    fail_bad_request(res, ctrl);
                    return;
                }
                Some(Cow::Owned(host_str.to_owned()))
            } else if let Some(authority) = req.uri().authority() {
                let auth_str = authority.as_str();
                if !is_valid_redirect_authority(auth_str) {
                    fail_bad_request(res, ctrl);
                    return;
                }
                Some(Cow::Owned(auth_str.to_owned()))
            } else {
                fail_bad_request(res, ctrl);
                return;
            }
        } else {
            if !self.no_op_warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "ForceHttps has neither `canonical_host(...)` nor `trust_host_header(true)` \
                     configured; non-HTTPS requests will not be redirected. Set \
                     `canonical_host(...)` for public services, or call `trust_host_header(true)` \
                     only when a trusted proxy validates the Host/:authority header."
                );
            }
            if self.fail_closed {
                fail_bad_request(res, ctrl);
                return;
            }
            None
        };

        if let Some(host) = redirect_base_host {
            let host = redirect_host(&host, self.https_port);
            let uri_parts = std::mem::take(req.uri_mut()).into_parts();
            let mut builder = Uri::builder().scheme(Scheme::HTTPS).authority(&*host);
            if let Some(path_and_query) = uri_parts.path_and_query {
                builder = builder.path_and_query(path_and_query);
            }
            if let Ok(uri) = builder.build() {
                res.body(ResBody::None);
                res.render(Redirect::permanent(uri.to_string()));
                ctrl.skip_rest();
            } else {
                // Fail closed: a malformed redirect target must not fall through to
                // serving the request over plaintext HTTP, which would defeat the
                // purpose of this middleware. Clear any body an earlier hoop may
                // have written so it cannot be leaked alongside the 400 status.
                fail_bad_request(res, ctrl);
            }
        }
    }
}

fn is_valid_redirect_authority(raw: &str) -> bool {
    if raw.is_empty()
        || raw.contains(['@', '/', '\\', '?', '#'])
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let Ok(authority) = raw.parse::<salvo_core::http::uri::Authority>() else {
        return false;
    };
    let host = authority.host();
    if host.is_empty() {
        return false;
    }
    if host.starts_with('[')
        && !host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok())
    {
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

fn redirect_host(host: &str, https_port: Option<u16>) -> Cow<'_, str> {
    let Some(port) = https_port else {
        return Cow::Borrowed(host);
    };
    // Strip any existing port before appending the configured one. IPv6 literals
    // are bracketed (`[::1]` / `[::1]:8080`), so the port separator is the colon
    // *after* the closing bracket — splitting on the first colon would land in
    // the middle of the address and corrupt it (`[:PORT`).
    let host_part = match host.rfind(']') {
        Some(close) => &host[..=close],
        None => host.split_once(':').map_or(host, |(h, _)| h),
    };
    Cow::Owned(format!("{host_part}:{port}"))
}

#[cfg(test)]
mod tests {
    use salvo_core::http::header::{HOST, LOCATION};
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};

    use super::*;

    #[test]
    fn test_redirect_host() {
        assert_eq!(redirect_host("example.com", Some(1234)), "example.com:1234");
        assert_eq!(
            redirect_host("example.com:5678", Some(1234)),
            "example.com:1234"
        );
        assert_eq!(redirect_host("example.com", Some(1234)), "example.com:1234");
        assert_eq!(redirect_host("example.com:1234", None), "example.com:1234");
        assert_eq!(redirect_host("example.com", None), "example.com");

        // IPv6 literals must keep the bracketed address intact and only swap the
        // trailing port, instead of being split at the first colon.
        assert_eq!(redirect_host("[::1]", Some(5443)), "[::1]:5443");
        assert_eq!(redirect_host("[::1]:8698", Some(5443)), "[::1]:5443");
        assert_eq!(
            redirect_host("[2001:db8::1]:8698", Some(5443)),
            "[2001:db8::1]:5443"
        );
        assert_eq!(redirect_host("[::1]:8698", None), "[::1]:8698");
        assert_eq!(redirect_host("[::1]", None), "[::1]");
    }

    #[handler]
    async fn hello() -> &'static str {
        "Hello World"
    }

    #[handler]
    async fn leak_plaintext(res: &mut Response) {
        res.render("leaked plaintext");
    }

    #[tokio::test]
    async fn test_fail_closed_clears_earlier_body() {
        // An earlier hoop writes a body, then `ForceHttps` hits a malformed
        // redirect target (`Host` with a space is not a valid authority) and
        // fails closed. The 400 must not leak the earlier plaintext body.
        let router = Router::with_hoop(leak_plaintext)
            .hoop(ForceHttps::new().trust_host_header(true))
            .goal(hello);
        let mut response = TestClient::get("http://127.0.0.1:8698/")
            .add_header(HOST, "bad host", true)
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        assert_ne!(
            response.take_string().await.unwrap_or_default(),
            "leaked plaintext"
        );
    }

    #[tokio::test]
    async fn test_redirect_handler() {
        let router =
            Router::with_hoop(ForceHttps::new().https_port(1234).trust_host_header(true))
                .goal(hello);
        let response = TestClient::get("http://127.0.0.1:8698/")
            .add_header(HOST, "127.0.0.1:8698", true)
            .send(router)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::PERMANENT_REDIRECT));
        assert_eq!(
            response.headers().get(LOCATION),
            Some(&"https://127.0.0.1:1234/".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn test_redirect_handler_does_not_trust_host_by_default() {
        let router = Router::with_hoop(ForceHttps::new()).goal(hello);
        let mut response = TestClient::get("http://127.0.0.1:8698/")
            .add_header(HOST, "attacker.example", true)
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.headers().get(LOCATION), None);
        assert_eq!(response.take_string().await.unwrap(), "Hello World");
    }

    #[tokio::test]
    async fn test_redirect_handler_prefers_host_over_uri_authority() {
        // Simulate an HTTP/1.1 absolute-form request where the request-line
        // authority points at an attacker-controlled host but the trusted
        // proxy has validated/rewritten the `Host` header to a safe value.
        // The redirect must follow the validated `Host`, not the URI.
        let router =
            Router::with_hoop(ForceHttps::new().trust_host_header(true)).goal(hello);
        let response = TestClient::get("http://evil.example/")
            .add_header(HOST, "public.example", true)
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::PERMANENT_REDIRECT));
        assert_eq!(
            response.headers().get(LOCATION),
            Some(&"https://public.example/".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn test_redirect_handler_uses_canonical_host() {
        let router = Router::with_hoop(ForceHttps::new().canonical_host("public.example.com"))
            .goal(hello);
        let response = TestClient::get("http://127.0.0.1:8698/")
            .add_header(HOST, "attacker.example", true)
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::PERMANENT_REDIRECT));
        assert_eq!(
            response.headers().get(LOCATION),
            Some(&"https://public.example.com/".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn redirects_follow_the_connection_scheme_independently_of_the_uri() {
        use salvo_core::conn::{ConnCtrl, SocketAddr};
        use salvo_core::http::ReqBody;
        use salvo_core::hyper::service::Service as _;

        let service = Service::new(
            Router::with_hoop(ForceHttps::new().canonical_host("public.example.com"))
                .path("hello")
                .goal(hello),
        );
        for transport in [Scheme::HTTP, Scheme::HTTPS] {
            for uri in ["/hello?q=1", "https://public.example.com/hello?q=1", "http://public.example.com/hello?q=1"] {
                let handler = service.hyper_handler(
                    SocketAddr::Unknown,
                    SocketAddr::Unknown,
                    transport.clone(),
                    None,
                    ConnCtrl::new(),
                    None,
                );
                let request = salvo_core::hyper::Request::builder()
                    .uri(uri)
                    .header(HOST, "public.example.com")
                    .header("x-forwarded-proto", "https")
                    .body(ReqBody::None)
                    .unwrap();
                let response = handler.call(request).await.unwrap();
                if transport == Scheme::HTTPS {
                    assert_eq!(response.status(), StatusCode::OK, "uri={uri}");
                    assert!(!response.headers().contains_key(LOCATION));
                } else {
                    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT, "uri={uri}");
                    assert_eq!(response.headers()[LOCATION], "https://public.example.com/hello?q=1");
                }
            }
        }
    }

    #[tokio::test]
    async fn trusted_middleware_can_explicitly_override_the_scheme() {
        #[handler]
        async fn trusted_proxy(req: &mut Request) {
            // A real deployment must validate the proxy before this override.
            *req.scheme_mut() = Scheme::HTTPS;
        }
        let service = Service::new(
            Router::with_hoop(trusted_proxy)
                .hoop(ForceHttps::new().canonical_host("public.example.com"))
                .goal(hello),
        );
        let response = TestClient::get("http://public.example.com/").send(&service).await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert!(!response.headers().contains_key(LOCATION));
    }

    #[tokio::test]
    async fn hyper_handler_ingress_preserves_validated_wire_host_over_absolute_form_uri() {
        use salvo_core::conn::{ConnCtrl, SocketAddr};
        use salvo_core::http::ReqBody;
        use salvo_core::hyper::service::Service as _;

        let service = Service::new(
            Router::with_path("hello")
                .get(hello)
                .hoop(ForceHttps::new().trust_host_header(true)),
        );
        let handler = service.hyper_handler(
            SocketAddr::Unknown,
            SocketAddr::Unknown,
            Scheme::HTTP,
            None,
            ConnCtrl::new(),
            None,
        );

        // Over real Hyper transport ingress, `GET http://evil.example/hello HTTP/1.1`
        // with proxy-validated `Host: public.example` must redirect to `public.example`.
        let req = salvo_core::hyper::Request::builder()
            .uri("http://evil.example/hello?x=1")
            .header(HOST, "public.example")
            .body(ReqBody::None)
            .unwrap();
        let res = handler.call(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(res.headers()[LOCATION], "https://public.example/hello?x=1");
    }

    #[tokio::test]
    async fn force_https_rejects_userinfo_slashes_duplicate_hosts_and_honors_fail_closed() {
        // 1. Userinfo `@`, slashes, backslashes, or invalid ports in `Host` must fail closed (400).
        let trust_service = Service::new(
            Router::with_hoop(leak_plaintext)
                .hoop(ForceHttps::new().trust_host_header(true))
                .goal(hello),
        );
        for bad_host in [
            "expected.com@evil.com",
            "evil.com/path",
            "evil.com\\path",
            "evil.com:99999",
            "",
        ] {
            let mut res = TestClient::get("http://127.0.0.1:8698/")
                .add_header(HOST, bad_host, true)
                .send(&trust_service)
                .await;
            assert_eq!(
                res.status_code,
                Some(StatusCode::BAD_REQUEST),
                "bad_host={bad_host:?}"
            );
            assert_ne!(
                res.take_string().await.unwrap_or_default(),
                "leaked plaintext"
            );
        }

        // 2. Duplicate `Host` headers even via direct `Service::handle` fail closed (400).
        let mut dup_req = TestClient::get("http://127.0.0.1:8698/").build();
        dup_req
            .headers_mut()
            .insert(HOST, "public.example".parse().unwrap());
        dup_req
            .headers_mut()
            .append(HOST, "evil.example".parse().unwrap());
        let dup_res = trust_service.handle(dup_req).await;
        assert_eq!(dup_res.status_code, Some(StatusCode::BAD_REQUEST));

        // 3. `ForceHttps::new().fail_closed(true)` rejects unconfigured HTTP requests with 400
        //    instead of falling through to plaintext HTTP, while HTTPS requests still succeed.
        let closed_service = Service::new(
            Router::with_hoop(leak_plaintext)
                .hoop(ForceHttps::new().fail_closed(true))
                .goal(hello),
        );
        let mut http_res = TestClient::get("http://public.example/")
            .send(&closed_service)
            .await;
        assert_eq!(http_res.status_code, Some(StatusCode::BAD_REQUEST));
        assert_ne!(
            http_res.take_string().await.unwrap_or_default(),
            "leaked plaintext"
        );

        let https_service =
            Service::new(Router::with_hoop(ForceHttps::new().fail_closed(true)).goal(hello));
        let mut https_res = TestClient::get("https://public.example/")
            .send(&https_service)
            .await;
        assert_eq!(https_res.status_code, Some(StatusCode::OK));
        assert_eq!(https_res.take_string().await.unwrap(), "Hello World");
    }
}
