//! Helpers shared by the [`Metrics`](crate::Metrics) and
//! [`Tracing`](crate::Tracing) middlewares for producing attribute values that
//! follow the OpenTelemetry semantic conventions.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use opentelemetry::Value;
use percent_encoding::percent_decode_str;
use salvo_core::http::header::HOST;
use salvo_core::http::uri::{Authority, Scheme};
use salvo_core::http::{Method, StatusCode, Version};
use salvo_core::{Request, Response};

/// Sentinel the conventions define for an `http.request.method` outside the
/// known set. This crate also uses it for a `url.scheme` outside its own known
/// set, for the same reason: keeping a client from choosing the value.
pub(crate) const OTHER: &str = "_OTHER";

/// Value substituted for a redacted query-string value.
const REDACTED_VALUE: &str = "REDACTED";

/// Query-string keys whose values the HTTP semantic conventions require to be
/// redacted before `url.query` is recorded.
const REDACTED_QUERY_KEYS: [&str; 4] = ["AWSAccessKeyId", "Signature", "sig", "X-Goog-Signature"];

/// A set of method names an application declared known, overriding the default.
pub(crate) type KnownMethods = HashSet<Arc<str>>;

/// Collects `methods` into the set accepted by [`known_method_value`].
pub(crate) fn known_methods<I, S>(methods: I) -> KnownMethods
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    methods
        .into_iter()
        .map(|method| Arc::from(method.as_ref()))
        .collect()
}

/// Returns the `http.request.method` value for `method`, or `None` when the
/// method is not known and has to be reported as [`OTHER`].
///
/// `known` overrides the default set, which is the methods RFC 9110 defines
/// plus `PATCH` from RFC 5789. Method names are matched case-sensitively, as
/// the conventions require.
pub(crate) fn known_method_value(method: &Method, known: Option<&KnownMethods>) -> Option<Value> {
    match known {
        Some(known) => known
            .get(method.as_str())
            .map(|method| Value::from(Arc::clone(method))),
        None => default_known_method(method.as_str()).map(Value::from),
    }
}

/// Returns `method` itself when it is one of the methods defined by RFC 9110 or
/// RFC 5789, so the value can be recorded without allocating.
fn default_known_method(method: &str) -> Option<&'static str> {
    Some(match method {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "CONNECT" => "CONNECT",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        "PATCH" => "PATCH",
        _ => return None,
    })
}

/// Returns the `url.scheme` value for `scheme`.
pub(crate) fn scheme_value(scheme: &Scheme) -> Cow<'static, str> {
    match known_scheme(scheme) {
        Some(scheme) => Cow::Borrowed(scheme),
        None => Cow::Owned(scheme.as_str().to_owned()),
    }
}

/// Returns the `url.scheme` value for `scheme`, drawn from a bounded set.
///
/// A request target may be given in absolute form, and salvo takes the scheme
/// from it in preference to the one the connection was accepted on, so the
/// value is client-controlled. Recording it verbatim would let a client open a
/// time series per scheme it invents, so a scheme a salvo server cannot
/// actually have spoken is reported as [`OTHER`], the way an unknown method is.
/// Spans, which are not aggregated by attribute value, keep the scheme sent.
pub(crate) fn bounded_scheme_value(scheme: &Scheme) -> &'static str {
    known_scheme(scheme).unwrap_or(OTHER)
}

/// Returns the schemes a salvo server speaks, so they can be recorded without
/// allocating.
fn known_scheme(scheme: &Scheme) -> Option<&'static str> {
    if scheme == &Scheme::HTTP {
        Some("http")
    } else if scheme == &Scheme::HTTPS {
        Some("https")
    } else {
        None
    }
}

/// Returns the `network.protocol.version` value for `version`.
///
/// The conventions spell the version out as `1.1` or `2`, not in the `HTTP/1.1`
/// form that [`Version`]'s `Debug` output uses. Versions the conventions do not
/// name return `None`, so the attribute is left out instead of guessed.
pub(crate) fn protocol_version(version: Version) -> Option<&'static str> {
    if version == Version::HTTP_11 {
        Some("1.1")
    } else if version == Version::HTTP_2 {
        Some("2")
    } else if version == Version::HTTP_3 {
        Some("3")
    } else if version == Version::HTTP_10 {
        Some("1.0")
    } else if version == Version::HTTP_09 {
        Some("0.9")
    } else {
        None
    }
}

/// Extracts `(server.address, server.port)` following the OpenTelemetry HTTP
/// server semantic conventions:
/// 1. Request URI authority (`:authority` / absolute-form)
/// 2. Single valid `Host` header (when origin-form has no URI authority)
/// 3. Local listener socket address (`req.local_addr()`)
pub(crate) fn server_address_and_port(req: &Request) -> (Option<String>, Option<u16>) {
    let authority = req.uri().authority().cloned().or_else(|| {
        let mut hosts = req.headers().get_all(HOST).iter();
        let host = hosts.next()?;
        if hosts.next().is_some() {
            return None;
        }
        let host = host.to_str().ok()?.trim();
        if host.is_empty() || host.contains('@') {
            return None;
        }
        host.parse::<Authority>().ok()
    });

    if let Some(authority) = authority {
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']');
        if !host.is_empty() {
            let port = authority
                .port_u16()
                .or_else(|| default_scheme_port(req.scheme()))
                .or_else(|| req.local_addr().port());
            return (Some(host.to_owned()), port);
        }
    }

    let local = req.local_addr();
    (local.ip().map(|ip| ip.to_string()), local.port())
}

fn default_scheme_port(scheme: &Scheme) -> Option<u16> {
    if scheme == &Scheme::HTTP {
        Some(80)
    } else if scheme == &Scheme::HTTPS {
        Some(443)
    } else {
        None
    }
}

/// Returns the `http.route` value for `req`, or `None` when no route matched
/// and the conventions ask for the attribute to be left out.
///
/// Must be called before the middleware hands the request on, because it reads
/// `res` to tell whether the request was routed at all.
///
/// Salvo reports a matched route without the leading separator the conventions
/// expect (`users/{id}`), and reports a goal mounted at the router root as an
/// empty string — the same value a request that matched nothing carries. The
/// service settles which one it is before middleware runs: it answers a request
/// that matched no route by pre-setting `404`/`405`, and leaves the status unset
/// when it did find one. So an untouched status means the request reached a
/// route, and `/` with nothing matched is the root route rather than a miss.
///
/// A hoop placed behind one that already set a status loses that signal and
/// reports no route for `/`, leaving the attribute out rather than filling it
/// with a route the request may not have taken.
#[cfg(feature = "matched-path")]
pub(crate) fn route_value(req: &Request, res: &Response) -> Option<String> {
    let matched_path = req.matched_path();
    if matched_path.is_empty() {
        return (res.status_code.is_none() && req.uri().path() == "/").then(|| "/".to_owned());
    }
    let mut route = String::with_capacity(matched_path.len() + 1);
    route.push('/');
    route.push_str(matched_path);
    Some(route)
}

/// Returns the buffered representation size, excluding HEAD and streams.
/// Service observers see the finalized body. Direct Handler calls can still
/// leave an empty error for a later catcher, so keep that fallback unmeasured.
pub(crate) fn final_body_size(method: &Method, res: &Response, status: StatusCode) -> Option<u64> {
    if *method == Method::HEAD {
        return None;
    }
    if (status.is_client_error() || status.is_server_error()) && res.body.is_none() {
        return None;
    }
    res.body.size()
}

/// Selects explicitly allowed fields before applying mandatory signature redaction.
/// Unknown fields (including their names) never reach the exported attribute.
pub(crate) fn allowed_query(query: &str, fields: &HashSet<String>) -> Option<String> {
    let selected = query
        .split('&')
        .filter(|pair| {
            let key = pair.split_once('=').map_or(*pair, |(key, _)| key);
            let key = key.replace('+', " ");
            percent_decode_str(&key)
                .decode_utf8()
                .is_ok_and(|key| fields.contains(key.as_ref()))
        })
        .collect::<Vec<_>>()
        .join("&");
    (!selected.is_empty()).then(|| redact_query(&selected).into_owned())
}

/// Replaces the values of well-known credential-bearing query keys with
/// `REDACTED`, keeping their keys, as the conventions require before
/// `url.query` is recorded.
pub(crate) fn redact_query(query: &str) -> Cow<'_, str> {
    if !needs_redaction(query) {
        return Cow::Borrowed(query);
    }
    let mut redacted = String::with_capacity(query.len());
    for (idx, pair) in query.split('&').enumerate() {
        if idx > 0 {
            redacted.push('&');
        }
        match pair.split_once('=') {
            Some((key, _)) if is_redacted_query_key(key) => {
                redacted.push_str(key);
                redacted.push('=');
                redacted.push_str(REDACTED_VALUE);
            }
            _ => redacted.push_str(pair),
        }
    }
    Cow::Owned(redacted)
}

/// Returns whether `query` carries any key whose value has to be redacted, so
/// the common case can borrow the query instead of rebuilding it.
fn needs_redaction(query: &str) -> bool {
    query.split('&').any(|pair| {
        pair.split_once('=')
            .is_some_and(|(key, _)| is_redacted_query_key(key))
    })
}

/// Returns whether a query key identifies a value that must be redacted.
///
/// Query parsers percent-decode names before exposing them to applications, so
/// the comparison must do the same. The original spelling is still emitted by
/// [`redact_query`], preventing an encoded name from changing unexpectedly.
fn is_redacted_query_key(key: &str) -> bool {
    REDACTED_QUERY_KEYS.contains(&key)
        || percent_decode_str(key)
            .decode_utf8()
            .is_ok_and(|decoded| REDACTED_QUERY_KEYS.contains(&decoded.as_ref()))
}

#[cfg(test)]
mod tests {
    use salvo_core::http::ResBody;

    use super::*;

    #[test]
    fn test_known_method_value_defaults() {
        for name in [
            "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
        ] {
            let method = Method::from_bytes(name.as_bytes()).expect("valid method");
            assert_eq!(known_method_value(&method, None), Some(Value::from(name)));
        }
    }

    #[test]
    fn test_known_method_value_is_case_sensitive() {
        let method = Method::from_bytes(b"get").expect("valid method");
        assert_eq!(known_method_value(&method, None), None);
    }

    #[test]
    fn test_known_method_value_unknown() {
        let method = Method::from_bytes(b"PROPFIND").expect("valid method");
        assert_eq!(known_method_value(&method, None), None);
    }

    #[test]
    fn test_known_method_value_override() {
        let known = known_methods(["GET", "PROPFIND"]);
        let propfind = Method::from_bytes(b"PROPFIND").expect("valid method");
        assert_eq!(
            known_method_value(&propfind, Some(&known)),
            Some(Value::from("PROPFIND"))
        );
        // The override replaces the default set instead of extending it.
        assert_eq!(known_method_value(&Method::POST, Some(&known)), None);
    }

    #[test]
    fn test_scheme_value() {
        assert_eq!(scheme_value(&Scheme::HTTP), "http");
        assert_eq!(scheme_value(&Scheme::HTTPS), "https");
        let ws: Scheme = "ws".parse().expect("valid scheme");
        assert_eq!(scheme_value(&ws), "ws");
    }

    #[test]
    fn test_bounded_scheme_value() {
        assert_eq!(bounded_scheme_value(&Scheme::HTTP), "http");
        assert_eq!(bounded_scheme_value(&Scheme::HTTPS), "https");
        // An absolute-form request target lets a client pick the scheme, so it
        // must not reach a metric dimension verbatim.
        let invented: Scheme = "salvo-is-great".parse().expect("valid scheme");
        assert_eq!(bounded_scheme_value(&invented), "_OTHER");
    }

    #[test]
    fn test_protocol_version() {
        assert_eq!(protocol_version(Version::HTTP_09), Some("0.9"));
        assert_eq!(protocol_version(Version::HTTP_10), Some("1.0"));
        assert_eq!(protocol_version(Version::HTTP_11), Some("1.1"));
        assert_eq!(protocol_version(Version::HTTP_2), Some("2"));
        assert_eq!(protocol_version(Version::HTTP_3), Some("3"));
    }

    #[cfg(feature = "matched-path")]
    #[test]
    fn test_route_value() {
        let mut req = Request::new();
        *req.uri_mut() = "/users/42".parse().expect("valid uri");
        *req.matched_path_mut() = "users/{id}".to_owned();
        assert_eq!(
            route_value(&req, &Response::new()).as_deref(),
            Some("/users/{id}")
        );
    }

    #[cfg(feature = "matched-path")]
    #[test]
    fn test_route_value_root_goal() {
        let mut req = Request::new();
        *req.uri_mut() = "/".parse().expect("valid uri");
        // Salvo reports a goal mounted at the router root with no matched parts,
        // and leaves the status unset for a request it did route.
        assert_eq!(route_value(&req, &Response::new()).as_deref(), Some("/"));
    }

    #[cfg(feature = "matched-path")]
    #[test]
    fn test_route_value_unmatched_root() {
        let mut req = Request::new();
        *req.uri_mut() = "/".parse().expect("valid uri");
        // The service answers a request that matched nothing by pre-setting the
        // status before middleware runs.
        let mut res = Response::new();
        res.status_code = Some(StatusCode::NOT_FOUND);
        assert_eq!(
            route_value(&req, &res),
            None,
            "an unmatched request for `/` is not the root route"
        );
    }

    #[cfg(feature = "matched-path")]
    #[test]
    fn test_route_value_unmatched() {
        let mut req = Request::new();
        *req.uri_mut() = "/nowhere".parse().expect("valid uri");
        assert_eq!(
            route_value(&req, &Response::new()),
            None,
            "an unmatched request carries no route rather than its raw path"
        );
    }

    #[test]
    fn test_final_body_size_skips_head() {
        let mut req = Request::new();
        *req.method_mut() = Method::HEAD;
        let mut res = Response::new();
        res.body = ResBody::Once("Hello".into());
        assert_eq!(final_body_size(req.method(), &res, StatusCode::OK), None);
    }

    #[test]
    fn test_final_body_size_skips_body_left_to_catcher() {
        let req = Request::new();
        let res = Response::new();
        assert_eq!(
            final_body_size(req.method(), &res, StatusCode::NOT_FOUND),
            None,
            "an empty error response is filled in after middleware returns"
        );
    }

    #[test]
    fn test_final_body_size_reports_buffered_body() {
        let req = Request::new();
        let mut res = Response::new();
        res.body = ResBody::Once("Hello".into());
        assert_eq!(final_body_size(req.method(), &res, StatusCode::OK), Some(5));
    }

    #[test]
    fn test_final_body_size_reports_empty_success() {
        let req = Request::new();
        let res = Response::new();
        assert_eq!(
            final_body_size(req.method(), &res, StatusCode::NO_CONTENT),
            Some(0)
        );
    }

    #[test]
    fn test_redact_query_keeps_untouched_query_borrowed() {
        let query = "q=OpenTelemetry&page=2";
        assert!(matches!(redact_query(query), Cow::Borrowed(_)));
        assert_eq!(redact_query(query), query);
    }

    #[test]
    fn test_redact_query_redacts_known_keys() {
        assert_eq!(
            redact_query("q=OpenTelemetry&sig=abc123"),
            "q=OpenTelemetry&sig=REDACTED"
        );
        assert_eq!(
            redact_query("AWSAccessKeyId=AKIA&Signature=xyz&X-Goog-Signature=zzz"),
            "AWSAccessKeyId=REDACTED&Signature=REDACTED&X-Goog-Signature=REDACTED"
        );
    }

    #[test]
    fn test_redact_query_redacts_percent_encoded_keys() {
        assert_eq!(
            redact_query("s%69g=secret&%53ignature=xyz&X-Goog-%53ignature=zzz"),
            "s%69g=REDACTED&%53ignature=REDACTED&X-Goog-%53ignature=REDACTED"
        );
    }

    #[test]
    fn test_redact_query_leaves_similar_keys_alone() {
        // `sig` matches exactly; `signal` and `design` only contain it.
        assert_eq!(redact_query("signal=1&design=2"), "signal=1&design=2");
    }

    #[test]
    fn test_redact_query_keeps_valueless_pairs() {
        assert_eq!(redact_query("sig=a&flag&b=2"), "sig=REDACTED&flag&b=2");
    }

    #[test]
    fn test_server_address_and_port_extraction() {
        // Explicit URI authority with port
        let mut req = Request::new();
        *req.uri_mut() = "http://api.example.com:8080/v1".parse().unwrap();
        assert_eq!(
            server_address_and_port(&req),
            (Some("api.example.com".to_owned()), Some(8080))
        );

        // IPv6 authority strips brackets and falls back to scheme default port
        let mut ipv6_req = Request::new();
        *ipv6_req.uri_mut() = "http://[::1]/v1".parse().unwrap();
        assert_eq!(
            server_address_and_port(&ipv6_req),
            (Some("::1".to_owned()), Some(80))
        );

        // Origin-form falls back to single valid Host header
        let mut host_req = Request::new();
        *host_req.uri_mut() = "/items".parse().unwrap();
        host_req
            .headers_mut()
            .insert(HOST, "shop.example.com:9443".parse().unwrap());
        assert_eq!(
            server_address_and_port(&host_req),
            (Some("shop.example.com".to_owned()), Some(9443))
        );

        // Fallback to local listener address when no authority or Host header exists
        let mut local_req = Request::new();
        let sock: std::net::SocketAddr = "10.0.0.8:3000".parse().unwrap();
        *local_req.local_addr_mut() = sock.into();
        assert_eq!(
            server_address_and_port(&local_req),
            (Some("10.0.0.8".to_owned()), Some(3000))
        );
    }
}
