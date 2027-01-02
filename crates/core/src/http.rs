//! HTTP types, request/response handling, and protocol utilities.
//!
//! This module provides the core HTTP abstractions used throughout Salvo:
//!
//! # Key Types
//!
//! | Type | Description |
//! |------|-------------|
//! | [`Request`] | Incoming HTTP request with body, headers, and metadata |
//! | [`Response`] | Outgoing HTTP response builder |
//! | [`ReqBody`] | Request body type supporting streaming |
//! | [`ResBody`] | Response body type with multiple representations |
//! | [`StatusError`] | HTTP error with status code and message |
//!
//! # Request Processing
//!
//! The [`Request`] type provides methods for:
//! - Accessing headers, method, URI, and query parameters
//! - Parsing body as JSON, form data, or multipart
//! - Extracting path parameters from the route
//! - Accessing cookies (with `cookie` feature)
//!
//! # Response Building
//!
//! The [`Response`] type supports:
//! - Setting status codes and headers
//! - Rendering various content types (JSON, HTML, text, etc.)
//! - Streaming responses
//! - Setting cookies
//!
//! # Error Handling
//!
//! Use [`StatusError`] for HTTP error responses:
//!
//! ```ignore
//! use salvo_core::http::StatusError;
//!
//! // Create common errors
//! let not_found = StatusError::not_found();
//! let bad_request = StatusError::bad_request().brief("Invalid input");
//!
//! // Custom error with details
//! let error = StatusError::internal_server_error()
//!     .brief("Database connection failed")
//!     .detail("Connection timeout after 30 seconds");
//! ```
//!
//! # Re-exports
//!
//! This module re-exports types from the `http` and `headers` crates for convenience:
//! - [`Method`], [`StatusCode`], [`HeaderMap`], [`HeaderName`], [`HeaderValue`]
//! - [`Version`], [`Mime`], and various header-related types

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub mod errors;
pub mod form;
pub mod mime;
mod range;
pub mod request;
pub mod response;
/// Cookie security policy helpers.
pub mod secure_cookie;
cfg_feature! {
    #![feature = "cookie"]
    pub use cookie;
}

pub use errors::{ParseError, ParseResult, StatusError, StatusResult};
pub use form::FormLimits;
cfg_feature! {
    #![feature = "rfc9457"]
    pub use errors::{NoExtensions, PROBLEM_JSON, PlainProblem, Problem};
}
pub use headers;
pub use http::method::Method;
pub use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header, method, uri};
pub use range::HttpRange;
pub use request::{DEFAULT_MAX_QUERY_FIELDS, MaxQueryFields, Request};
pub use secure_cookie::SecureCookiePolicy;
pub mod body;
pub use body::{Body, BufferedBody, ReqBody, ResBody};
pub use http::version::Version;
pub use mime::Mime;
pub use response::Response;

// httpdate can format timestamps from 1970 through the last second of 9999.
#[allow(clippy::trivially_copy_pass_by_ref)]
pub(crate) fn http_date_encodable(time: &SystemTime) -> bool {
    time.duration_since(UNIX_EPOCH)
        .is_ok_and(|elapsed| elapsed.as_secs() < 253_402_300_800)
}

pub(crate) fn http_date_precision(time: SystemTime) -> SystemTime {
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => UNIX_EPOCH + Duration::from_secs(dur.as_secs()),
        Err(err) => {
            let dur = err.duration();
            let secs = dur.as_secs() + u64::from(dur.subsec_nanos() > 0);
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(secs))
                .unwrap_or(time)
        }
    }
}

#[cfg(feature = "cookie")]
pub(crate) fn parse_cookie_with_raw_name(value: &str) -> Option<cookie::Cookie<'static>> {
    let mut cookie = cookie::Cookie::parse(value).ok()?.into_owned();
    // Names are wire identifiers; only values use the compatibility decoder.
    if cookie.value().contains('%') {
        let value = percent_encoding::percent_decode_str(cookie.value())
            .decode_utf8()
            .ok()?
            .into_owned();
        cookie.set_value(value);
    }
    Some(cookie)
}

#[doc(hidden)]
pub fn append_vary_header(headers: &mut HeaderMap, vary_by: &'static str) {
    if headers.contains_key(header::VARY) {
        let already_varies = headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|value| {
                let value = value.trim();
                value == "*" || value.eq_ignore_ascii_case(vary_by)
            });
        if already_varies {
            return;
        }
    }
    headers.append(header::VARY, HeaderValue::from_static(vary_by));
}

#[doc(hidden)]
#[must_use]
pub fn parse_accept_encoding(header: &str) -> Vec<(String, u8)> {
    parse_accept_encoding_impl(header, 100, |value| {
        value.parse::<f32>().map(|f| (f * 100.0) as u8).ok()
    })
}

/// Parse encoding preferences using the full three-decimal precision of RFC 9110.
///
/// Valid quality values are represented as integers from 0 through 1000.
/// [`parse_accept_encoding`] retains its original percentage-based return values.
#[doc(hidden)]
#[must_use]
pub fn parse_accept_encoding_with_quality(header: &str) -> Vec<(String, u16)> {
    parse_accept_encoding_impl(header, 1000, parse_quality_thousandths)
}

fn parse_quality_thousandths(value: &str) -> Option<u16> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() <= 3
        && fraction.bytes().all(|byte| byte.is_ascii_digit())
        && (whole == "0" || whole == "1" && fraction.bytes().all(|byte| byte == b'0'))
    {
        let mut quality = if whole == "1" { 1000 } else { 0 };
        let mut scale = 100;
        for digit in fraction.bytes() {
            quality += u16::from(digit - b'0') * scale;
            scale /= 10;
        }
        return Some(quality);
    }

    // Keep the previous recovery policy for non-conforming weights, including
    // float syntax, out-of-range values, and failed parses. Only valid RFC
    // qvalues gain precision; malformed input must not acquire new meaning.
    value
        .parse::<f32>()
        .map(|f| u16::from((f * 100.0) as u8) * 10)
        .ok()
}

fn parse_accept_encoding_impl<Q: Copy + Ord>(
    header: &str,
    default_quality: Q,
    parse_quality: impl Fn(&str) -> Option<Q>,
) -> Vec<(String, Q)> {
    let mut vec = header
        .split(',')
        .filter_map(|s| {
            let mut iter = s.trim().split(';');
            let (algo, q) = (iter.next()?, iter.next());
            // Content codings and the `q` parameter name are case-insensitive.
            let algo = algo.trim().to_ascii_lowercase();
            let q = q
                .and_then(|q| {
                    let (name, value) = q.trim().split_once('=')?;
                    if !name.eq_ignore_ascii_case("q") {
                        return None;
                    }
                    parse_quality(value)
                })
                .unwrap_or(default_quality);
            Some((algo, q))
        })
        .collect::<Vec<(String, Q)>>();

    vec.sort_by(|(_, a), (_, b)| b.cmp(a));

    vec
}

// Keep diagnostic metadata useful without depending on the transport
// marking credentials as sensitive.
struct DebugHeaders<'a>(&'a HeaderMap);

impl std::fmt::Debug for DebugHeaders<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (name, value) in self.0 {
            match *name {
                header::AUTHORIZATION
                | header::PROXY_AUTHORIZATION
                | header::COOKIE
                | header::SET_COOKIE => map.entry(name, &"[redacted]"),
                _ => map.entry(name, value),
            };
        }
        map.finish()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn diagnostics_omit_credentials_and_queries() {
        let mut req = super::Request::default();
        *req.uri_mut() = "/resource?token=secret".parse().unwrap();
        for name in ["authorization", "proxy-authorization", "cookie"] {
            req.headers_mut().append(name, "secret".parse().unwrap());
        }
        let mut res = super::Response::new();
        res.headers_mut()
            .append("set-cookie", "secret".parse().unwrap());
        for output in [format!("{req:#?}"), format!("{res:?}"), format!("{res}")] {
            assert!(!output.contains("secret"));
            assert!(output.contains("[redacted]"));
        }
        assert!(format!("{req:?}").contains("/resource"));
        assert_eq!(req.headers()["authorization"], "secret");
    }

    use super::{parse_accept_encoding, parse_accept_encoding_with_quality};

    #[test]
    fn malformed_encoding_weights_keep_the_previous_recovery_policy() {
        for value in [
            "invalid", "NaN", "-1", "2", "1e-3", "0.0001", "0.1234", "1.001", "1e3",
        ] {
            let header = format!("gzip;q={value}");
            let legacy = parse_accept_encoding(&header)[0].1;
            assert_eq!(
                parse_accept_encoding_with_quality(&header)[0].1,
                u16::from(legacy) * 10,
                "{value}"
            );
        }
    }

    #[test]
    fn percentage_helper_keeps_its_existing_return_values() {
        let parsed: Vec<(String, u8)> = parse_accept_encoding("gzip;q=0.001, br;q=0.109");
        assert_eq!(parsed, [("br".to_owned(), 10), ("gzip".to_owned(), 0)]);
    }
}
