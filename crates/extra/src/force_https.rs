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
///
/// Fails closed with `400 Bad Request` by default when neither
/// [`Self::canonical_host`] nor [`Self::trust_host_header`] is configured.
pub struct ForceHttps {
    https_port: Option<u16>,
    canonical_host: Option<String>,
    trust_host_header: bool,
    fail_closed: bool,
    skipper: Option<Box<dyn Skipper>>,
    no_op_warned: AtomicBool,
}

impl Default for ForceHttps {
    fn default() -> Self {
        Self {
            https_port: None,
            canonical_host: None,
            trust_host_header: false,
            fail_closed: true,
            skipper: None,
            no_op_warned: AtomicBool::new(false),
        }
    }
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
    ///
    /// Enabled (`true`) by default. Pass `false` only if unconfigured HTTP requests
    /// should fall through over plaintext HTTP.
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
            if req.has_ambiguous_authority() {
                fail_bad_request(res, ctrl);
                return;
            }
            let mut host_headers = req.headers().get_all(header::HOST).iter();
            let first_host = host_headers.next();
            if first_host.is_some() && host_headers.next().is_some() {
                fail_bad_request(res, ctrl);
                return;
            }
            let uri_authority = req.uri().authority().map(|a| a.as_str().to_owned());
            if let (Some(auth_str), Some(host_val)) = (uri_authority.as_deref(), first_host)
                && !host_val
                    .as_bytes()
                    .eq_ignore_ascii_case(auth_str.as_bytes())
            {
                fail_bad_request(res, ctrl);
                return;
            }
            if let Some(host_val) = first_host {
                let Ok(host_str) = host_val.to_str() else {
                    fail_bad_request(res, ctrl);
                    return;
                };
                if !is_valid_redirect_authority(host_str) {
                    fail_bad_request(res, ctrl);
                    return;
                }
                Some(Cow::Owned(host_str.to_owned()))
            } else if let Some(auth_str) = uri_authority {
                if !is_valid_redirect_authority(&auth_str) {
                    fail_bad_request(res, ctrl);
                    return;
                }
                Some(Cow::Owned(auth_str))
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
        let router = Router::with_hoop(leak_plaintext)
            .hoop(ForceHttps::new())
            .goal(hello);
        let mut response = TestClient::get("http://127.0.0.1:8698/")
            .add_header(HOST, "attacker.example", true)
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(response.headers().get(LOCATION), None);
        assert_ne!(
            response.take_string().await.unwrap_or_default(),
            "leaked plaintext"
        );

        let pass_through = Router::with_hoop(ForceHttps::new().fail_closed(false)).goal(hello);
        let mut open_res = TestClient::get("http://127.0.0.1:8698/")
            .add_header(HOST, "attacker.example", true)
            .send(pass_through)
            .await;
        assert_eq!(open_res.status_code, Some(StatusCode::OK));
        assert_eq!(open_res.headers().get(LOCATION), None);
        assert_eq!(open_res.take_string().await.unwrap(), "Hello World");
    }

    #[tokio::test]
    async fn test_redirect_handler_rejects_conflicting_uri_authority_and_host() {
        // When an HTTP/1.1 absolute-form request carries conflicting request-target
        // authority and `Host` header values, `trust_host_header(true)` (without
        // `canonical_host`) must fail closed with 400 Bad Request rather than
        // guessing between two competing authority sources.
        let router = Router::with_hoop(leak_plaintext)
            .hoop(ForceHttps::new().trust_host_header(true))
            .goal(hello);
        let mut response = TestClient::get("http://evil.example/")
            .add_header(HOST, "public.example", true)
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(!response.headers().contains_key(LOCATION));
        assert_ne!(
            response.take_string().await.unwrap_or_default(),
            "leaked plaintext"
        );
    }

    #[tokio::test]
    async fn test_redirect_handler_uses_canonical_host() {
        use salvo_core::conn::{ConnCtrl, SocketAddr};
        use salvo_core::http::ReqBody;
        use salvo_core::hyper::service::Service as _;

        let router = Router::with_path("hello")
            .hoop(ForceHttps::new().canonical_host("public.example.com"))
            .goal(hello);
        let service = Service::new(router);
        let response = TestClient::get("http://evil.example:8698/hello?x=1")
            .add_header(HOST, "attacker.example", true)
            .send(&service)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::PERMANENT_REDIRECT));
        assert_eq!(
            response.headers().get(LOCATION),
            Some(&"https://public.example.com/hello?x=1".parse().unwrap())
        );

        let handler = service.hyper_handler(
            SocketAddr::Unknown,
            SocketAddr::Unknown,
            Scheme::HTTP,
            None,
            ConnCtrl::new(),
            None,
        );
        let hyper_req = salvo_core::hyper::Request::builder()
            .uri("http://evil.example/hello?x=1")
            .header(HOST, "other.example")
            .body(ReqBody::None)
            .unwrap();
        let hyper_res = handler.call(hyper_req).await.unwrap();
        assert_eq!(hyper_res.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            hyper_res.headers()[LOCATION],
            "https://public.example.com/hello?x=1"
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
    async fn hyper_handler_and_tower_passthrough_reject_ambiguous_authority_while_allowing_matching() {
        use salvo_core::conn::{ConnCtrl, SocketAddr};
        use salvo_core::http::ReqBody;
        use salvo_core::hyper::service::Service as _;

        let service = Service::new(
            Router::with_path("hello")
                .hoop(leak_plaintext)
                .hoop(ForceHttps::new().trust_host_header(true))
                .get(hello),
        );
        let handler = service.hyper_handler(
            SocketAddr::Unknown,
            SocketAddr::Unknown,
            Scheme::HTTP,
            None,
            ConnCtrl::new(),
            None,
        );

        // 1. Conflicting absolute-form `GET http://evil.example/hello HTTP/1.1` + `Host: public.example`
        //    must fail closed with 400 Bad Request and no Location header.
        let conflict = salvo_core::hyper::Request::builder()
            .uri("http://evil.example/hello?x=1")
            .header(HOST, "public.example")
            .body(ReqBody::None)
            .unwrap();
        let res = handler.call(conflict).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(!res.headers().contains_key(LOCATION));

        // 2. Origin-form `GET /hello?x=1 HTTP/1.1` + `Host: public.example` and case-insensitively
        //    matching absolute-form `GET http://Public.Example/hello?x=1` + `Host: public.example`
        //    both redirect cleanly with 308.
        for (uri, expected_loc) in [
            ("/hello?x=1", "https://public.example/hello?x=1"),
            (
                "http://Public.Example/hello?x=1",
                "https://Public.Example/hello?x=1",
            ),
        ] {
            let ok_req = salvo_core::hyper::Request::builder()
                .uri(uri)
                .header(HOST, "public.example")
                .body(ReqBody::None)
                .unwrap();
            let ok_res = handler.call(ok_req).await.unwrap();
            assert_eq!(ok_res.status(), StatusCode::PERMANENT_REDIRECT, "uri={uri}");
            assert_eq!(ok_res.headers()[LOCATION], expected_loc, "uri={uri}");
        }

        // 3. Passing through a no-op Tower layer (`Identity`) or a path/query-rewriting
        //    Tower layer preserves `ambiguous_authority` across `strip_to_hyper` / `merge_hyper`
        //    so `ForceHttps` still fails closed with 400.
        #[cfg(feature = "tower-compat")]
        {
            use crate::tower_compat::TowerLayerCompat as _;

            let tower_service = Service::new(
                Router::with_path("hello")
                    .hoop(tower::layer::util::Identity::new().compat())
                    .hoop(leak_plaintext)
                    .hoop(ForceHttps::new().trust_host_header(true))
                    .get(hello),
            );
            let tower_handler = tower_service.hyper_handler(
                SocketAddr::Unknown,
                SocketAddr::Unknown,
                Scheme::HTTP,
                None,
                ConnCtrl::new(),
                None,
            );
            let tower_conflict = salvo_core::hyper::Request::builder()
                .uri("http://evil.example/hello?x=1")
                .header(HOST, "public.example")
                .body(ReqBody::None)
                .unwrap();
            let tower_res = tower_handler.call(tower_conflict).await.unwrap();
            assert_eq!(tower_res.status(), StatusCode::BAD_REQUEST);
            assert!(!tower_res.headers().contains_key(LOCATION));

            // Path/query rewrite keeping existing URI authority (`http://evil.example/legacy` ->
            // `http://evil.example/hello?rewritten=1`).
            let preserve_authority_rewrite = tower::util::MapRequestLayer::new(
                |mut req: salvo_core::hyper::Request<ReqBody>| {
                    let mut parts = req.uri().clone().into_parts();
                    parts.path_and_query = Some("/hello?rewritten=1".parse().unwrap());
                    *req.uri_mut() = salvo_core::http::uri::Uri::from_parts(parts).unwrap();
                    req
                },
            );
            let rewrite_service = Service::new(
                Router::with_path("{**path}")
                    .hoop(preserve_authority_rewrite.compat())
                    .hoop(leak_plaintext)
                    .hoop(ForceHttps::new().trust_host_header(true))
                    .get(hello),
            );
            let rewrite_handler = rewrite_service.hyper_handler(
                SocketAddr::Unknown,
                SocketAddr::Unknown,
                Scheme::HTTP,
                None,
                ConnCtrl::new(),
                None,
            );
            let rewrite_ok = salvo_core::hyper::Request::builder()
                .uri("/legacy?x=1")
                .header(HOST, "public.example")
                .body(ReqBody::None)
                .unwrap();
            let rewrite_ok_res = rewrite_handler.call(rewrite_ok).await.unwrap();
            assert_eq!(rewrite_ok_res.status(), StatusCode::PERMANENT_REDIRECT);
            assert_eq!(
                rewrite_ok_res.headers()[LOCATION],
                "https://public.example/hello?rewritten=1"
            );

            let rewrite_conflict = salvo_core::hyper::Request::builder()
                .uri("http://evil.example/legacy?x=1")
                .header(HOST, "public.example")
                .body(ReqBody::None)
                .unwrap();
            let rewrite_res = rewrite_handler.call(rewrite_conflict).await.unwrap();
            assert_eq!(rewrite_res.status(), StatusCode::BAD_REQUEST);
            assert!(!rewrite_res.headers().contains_key(LOCATION));

            // Origin-form path rewrite (`*req.uri_mut() = "/hello?origin=1".parse()`) where the
            // Tower layer strips URI authority without replacing `Host`.
            let origin_form_rewrite = tower::util::MapRequestLayer::new(
                |mut req: salvo_core::hyper::Request<ReqBody>| {
                    *req.uri_mut() = "/hello?origin=1".parse().unwrap();
                    req
                },
            );
            let origin_rewrite_service = Service::new(
                Router::with_path("{**path}")
                    .hoop(origin_form_rewrite.compat())
                    .hoop(leak_plaintext)
                    .hoop(ForceHttps::new().trust_host_header(true))
                    .get(hello),
            );
            let origin_rewrite_handler = origin_rewrite_service.hyper_handler(
                SocketAddr::Unknown,
                SocketAddr::Unknown,
                Scheme::HTTP,
                None,
                ConnCtrl::new(),
                None,
            );
            let origin_rewrite_ok = salvo_core::hyper::Request::builder()
                .uri("/legacy?x=1")
                .header(HOST, "public.example")
                .body(ReqBody::None)
                .unwrap();
            let origin_rewrite_ok_res = origin_rewrite_handler
                .call(origin_rewrite_ok)
                .await
                .unwrap();
            assert_eq!(
                origin_rewrite_ok_res.status(),
                StatusCode::PERMANENT_REDIRECT
            );
            assert_eq!(
                origin_rewrite_ok_res.headers()[LOCATION],
                "https://public.example/hello?origin=1"
            );

            let origin_rewrite_conflict = salvo_core::hyper::Request::builder()
                .uri("http://evil.example/legacy?x=1")
                .header(HOST, "public.example")
                .body(ReqBody::None)
                .unwrap();
            let origin_rewrite_res = origin_rewrite_handler
                .call(origin_rewrite_conflict)
                .await
                .unwrap();
            assert_eq!(origin_rewrite_res.status(), StatusCode::BAD_REQUEST);
            assert!(!origin_rewrite_res.headers().contains_key(LOCATION));

            // Case-only normalization of `Host` and/or URI authority (`EVIL.example` ->
            // `evil.example`) must also preserve `ambiguous_authority`.
            let lowercase_host_layer = tower::util::MapRequestLayer::new(
                |mut req: salvo_core::hyper::Request<ReqBody>| {
                    if let Some(val) = req
                        .headers()
                        .get(HOST)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_ascii_lowercase)
                    {
                        req.headers_mut().insert(HOST, val.parse().unwrap());
                    }
                    let mut parts = req.uri().clone().into_parts();
                    if let Some(auth) = parts.authority.as_ref() {
                        parts.authority =
                            Some(auth.as_str().to_ascii_lowercase().parse().unwrap());
                    }
                    *req.uri_mut() = salvo_core::http::uri::Uri::from_parts(parts).unwrap();
                    req
                },
            );
            let lowercase_service = Service::new(
                Router::with_path("hello")
                    .hoop(lowercase_host_layer.compat())
                    .hoop(leak_plaintext)
                    .hoop(ForceHttps::new().trust_host_header(true))
                    .get(hello),
            );
            let lowercase_handler = lowercase_service.hyper_handler(
                SocketAddr::Unknown,
                SocketAddr::Unknown,
                Scheme::HTTP,
                None,
                ConnCtrl::new(),
                None,
            );
            let lowercase_conflict = salvo_core::hyper::Request::builder()
                .uri("http://EVIL.example/hello?x=1")
                .header(HOST, "public.example")
                .body(ReqBody::None)
                .unwrap();
            let lowercase_res = lowercase_handler.call(lowercase_conflict).await.unwrap();
            assert_eq!(lowercase_res.status(), StatusCode::BAD_REQUEST);
            assert!(!lowercase_res.headers().contains_key(LOCATION));
        }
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
