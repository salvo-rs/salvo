//! Error catching and custom error page handling.
//!
//! When a [`Response`] has an error status code (4xx or 5xx) and an empty body,
//! Salvo uses a `Catcher` to generate a user-friendly error page.
//!
//! # Overview
//!
//! The catcher system provides:
//!
//! - **Default error pages** in multiple formats (HTML, JSON, XML, Plain text)
//! - **Custom error handlers** for specific status codes or error types
//! - **Middleware-style chaining** of error handlers
//! - **Content negotiation** based on the `Accept` header
//!
//! Plain text errors are always available. Built-in HTML, JSON and XML output
//! require `catcher-html`, `catcher-json` and `catcher-xml`, respectively (all
//! enabled by default). Unsupported formats fall back to HTML when enabled,
//! otherwise plain text. These features do not restrict custom handlers or
//! ordinary JSON/XML response writers.
//!
//! # Basic Usage
//!
//! Add a default catcher to your service:
//!
//! ```no_run
//! use salvo_core::catcher::Catcher;
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn hello() -> &'static str {
//!     "hello"
//! }
//!
//! let router = Router::new().get(hello);
//! let _service = Service::new(router).catcher(Catcher::default());
//! ```
//!
//! # Custom Error Handlers
//!
//! Create custom handlers for specific errors:
//!
//! ```
//! use salvo_core::catcher::Catcher;
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn handle404(res: &mut Response, ctrl: &mut FlowCtrl) {
//!     if let Some(StatusCode::NOT_FOUND) = res.status_code {
//!         res.render("custom 404 error page");
//!         ctrl.skip_rest();
//!     }
//! }
//!
//! let _service = Service::new(Router::new()).catcher(Catcher::default().hoop(handle404));
//! ```
//!
//! # Multiple Error Handlers
//!
//! Chain multiple handlers for different error types:
//!
//! ```
//! use salvo_core::catcher::Catcher;
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn handle404(_res: &mut Response) {}
//!
//! #[handler]
//! async fn handle500(_res: &mut Response) {}
//!
//! #[handler]
//! async fn handle_api_errors(_res: &mut Response) {}
//!
//! let catcher = Catcher::default()
//!     .hoop(handle404)
//!     .hoop(handle500)
//!     .hoop(handle_api_errors);
//! let _ = catcher;
//! ```
//!
//! Handlers are called in order. Use [`FlowCtrl::skip_rest()`] to stop processing.
//!
//! # Response Formats
//!
//! The default [`Catcher`] supports sending error pages in multiple formats
//! based on the request's `Accept` header:
//!
//! | Accept Header | Response Format |
//! |---------------|-----------------|
//! | `text/html` | HTML page with styling |
//! | `application/json` | JSON object |
//! | `application/xml` | XML document |
//! | `text/plain` | Plain text |
//!
//! # Environment Variables
//!
//! Control error detail visibility with `SALVO_STATUS_ERROR`:
//!
//! ```sh
//! # Show full details (not recommended for production)
//! SALVO_STATUS_ERROR=force_detail,force_cause
//!
//! # Show details only in debug builds
//! SALVO_STATUS_ERROR=debug_detail,debug_cause
//!
//! # Never show details (secure default)
//! SALVO_STATUS_ERROR=never_detail,never_cause
//! ```
//!
//! Options:
//! - `force_detail` / `debug_detail` / `never_detail`: Control error detail visibility
//! - `force_cause` / `debug_cause` / `never_cause`: Control error cause visibility

use std::borrow::Cow;
use std::collections::HashSet;
use std::env;
use std::fmt::{self, Debug, Formatter};
use std::sync::{Arc, LazyLock, OnceLock};

use async_trait::async_trait;
use bytes::Bytes;
use mime::Mime;
#[cfg(any(feature = "catcher-json", feature = "catcher-xml"))]
use serde::Serialize;

use crate::handler::{Handler, WhenHoop};
use crate::http::mime::negotiate_accept_mime;
use crate::http::{Request, ResBody, Response, StatusCode, StatusError, header};
use crate::{Depot, FlowCtrl};

static SUPPORTED_FORMATS: &[mime::Name<'static>] = &[
    #[cfg(feature = "catcher-json")]
    mime::JSON,
    #[cfg(feature = "catcher-html")]
    mime::HTML,
    #[cfg(feature = "catcher-xml")]
    mime::XML,
    mime::PLAIN,
];
static STATUS_ERROR_SETS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "force_detail",
        "debug_detail",
        "never_detail",
        "force_cause",
        "debug_cause",
        "never_cause",
    ])
});

/// Cached parsed `SALVO_STATUS_ERROR` environment variable options.
static PARSED_ENV_SETS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    env::var("SALVO_STATUS_ERROR")
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| {
            let s = s.trim().to_lowercase();
            if STATUS_ERROR_SETS.contains(s.as_str()) {
                Some(s)
            } else if s.is_empty() {
                None
            } else {
                tracing::warn!("unknown SALVO_STATUS_ERROR option: {}", s);
                None
            }
        })
        .collect::<HashSet<_>>()
});
#[cfg(feature = "catcher-html")]
const SALVO_LINK: &str = r#"<a href="https://salvo.rs" target="_blank">salvo</a>"#;

/// `Catcher` is used to catch errors.
///
/// View [module level documentation](index.html) for more details.
pub struct Catcher {
    goal: Arc<dyn Handler>,
    hoops: Vec<Arc<dyn Handler>>,
    cached_chain: OnceLock<Arc<[Arc<dyn Handler>]>>,
}
impl Default for Catcher {
    /// Creates a new `Catcher` with [`DefaultGoal`] as its handler.
    fn default() -> Self {
        Self {
            goal: Arc::new(DefaultGoal::new()),
            hoops: vec![],
            cached_chain: OnceLock::new(),
        }
    }
}
impl Debug for Catcher {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Catcher").finish()
    }
}
impl Catcher {
    /// Creates a new `Catcher`.
    pub fn new<H: Handler>(goal: H) -> Self {
        Self {
            goal: Arc::new(goal),
            hoops: vec![],
            cached_chain: OnceLock::new(),
        }
    }

    /// Get current catcher's middlewares reference.
    #[inline]
    #[must_use]
    pub fn hoops(&self) -> &Vec<Arc<dyn Handler>> {
        &self.hoops
    }
    /// Get current catcher's middlewares mutable reference.
    #[inline]
    pub fn hoops_mut(&mut self) -> &mut Vec<Arc<dyn Handler>> {
        self.cached_chain = OnceLock::new();
        &mut self.hoops
    }

    /// Add a handler as middleware, it will run the handler when error caught.
    #[inline]
    #[must_use]
    pub fn hoop<H: Handler>(mut self, hoop: H) -> Self {
        self.hoops.push(Arc::new(hoop));
        self.cached_chain = OnceLock::new();
        self
    }

    /// Add a handler as middleware. It runs the handler when an error is caught,
    /// but only when the filter returns `true`.
    #[inline]
    #[must_use]
    pub fn hoop_when<H, F>(mut self, hoop: H, filter: F) -> Self
    where
        H: Handler,
        F: Fn(&Request, &Depot) -> bool + Send + Sync + 'static,
    {
        self.hoops.push(Arc::new(WhenHoop {
            inner: hoop,
            filter,
        }));
        self.cached_chain = OnceLock::new();
        self
    }

    /// Catch error and send error page.
    pub async fn catch(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        conn: crate::ConnCtrl,
    ) {
        let chain = self
            .cached_chain
            .get_or_init(|| {
                let mut handlers = Vec::with_capacity(self.hoops.len() + 1);
                handlers.extend(self.hoops.iter().cloned());
                handlers.push(self.goal.clone());
                Arc::from(handlers)
            })
            .clone();
        let mut ctrl = FlowCtrl::for_catcher_chain(chain, conn);
        ctrl.call_next(req, depot, res).await;
    }
}

/// Default [`Handler`] used as goal for [`Catcher`].
///
/// If the HTTP status is an error, and no custom handler catches it or writes a body,
/// `DefaultGoal` is used to handle it.
///
/// `DefaultGoal` supports sending error pages in `XML`, `JSON`, `HTML`, `Text` formats.
#[derive(Default, Debug)]
pub struct DefaultGoal {
    footer: Option<Cow<'static, str>>,
}
impl DefaultGoal {
    /// Creates a new `DefaultGoal`.
    #[must_use]
    pub fn new() -> Self {
        Self { footer: None }
    }
    /// Creates a new `DefaultGoal` with a custom footer.
    #[inline]
    #[must_use]
    pub fn with_footer(footer: impl Into<Cow<'static, str>>) -> Self {
        Self::new().footer(footer)
    }

    /// Set custom footer which is only used in html error page.
    ///
    /// If footer is `None`, then use default footer.
    /// Default footer is `<a href="https://salvo.rs" target="_blank">salvo</a>`.
    #[must_use]
    pub fn footer(mut self, footer: impl Into<Cow<'static, str>>) -> Self {
        self.footer = Some(footer.into());
        self
    }
}
#[async_trait]
impl Handler for DefaultGoal {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let status = res.status_code.unwrap_or(StatusCode::NOT_FOUND);
        if (status.is_server_error() || status.is_client_error())
            && (res.body.is_none() || res.body.is_error())
        {
            write_error_default(req, res, self.footer.as_deref());
        }
    }
}

cfg_feature! {
    #![feature = "rfc9457"]
    /// A [`Catcher`] goal that renders errors as RFC 9457 [`Problem`](crate::http::Problem)
    /// details.
    ///
    /// Unlike [`DefaultGoal`], this goal always produces an
    /// `application/problem+json` response and does not perform content negotiation.
    ///
    /// # Example
    ///
    /// ```
    /// use salvo_core::catcher::{Catcher, ProblemGoal};
    ///
    /// let catcher = Catcher::new(ProblemGoal::new());
    /// # let _ = catcher;
    /// ```
    #[derive(Default, Debug)]
    pub struct ProblemGoal;

    impl ProblemGoal {
        /// Creates a new RFC 9457 problem details catcher goal.
        #[must_use]
        pub fn new() -> Self {
            Self
        }
    }

    #[async_trait]
    impl Handler for ProblemGoal {
        async fn handle(
            &self,
            _req: &mut Request,
            _depot: &mut Depot,
            res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            let status = res.status_code.unwrap_or(StatusCode::NOT_FOUND);
            if (status.is_server_error() || status.is_client_error())
                && (res.body.is_none() || res.body.is_error())
            {
                let problem = if let ResBody::Error(error) = &res.body {
                    crate::http::Problem::from(error)
                } else {
                    crate::http::Problem::new(status)
                };
                res.render(problem);
            }
        }
    }
}

/// Escapes text interpolated into the HTML error page so that request-derived
/// content (e.g. via `StatusError::brief`/`detail`/`cause`) cannot inject markup
/// (reflected XSS).
#[cfg(feature = "catcher-html")]
fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(feature = "catcher-html")]
fn status_error_html(
    code: StatusCode,
    name: &str,
    brief: &str,
    detail: Option<&str>,
    cause: Option<&str>,
    footer: Option<&str>,
) -> String {
    let name = html_escape(name);
    let brief = html_escape(brief);
    let detail = detail
        .map(|detail| format!("<pre>{}</pre>", html_escape(detail)))
        .unwrap_or_default();
    let cause = cause
        .map(|cause| format!("<pre>{}</pre>", html_escape(cause)))
        .unwrap_or_default();
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width">
    <title>{0}: {1}</title>
    <style>
    :root {{
        --bg-color: #fff;
        --text-color: #222;
    }}
    body {{
        background: var(--bg-color);
        color: var(--text-color);
        text-align: center;
    }}
    pre {{ text-align: left; padding: 0 1rem; }}
    footer{{text-align:center;}}
    @media (prefers-color-scheme: dark) {{
        :root {{
            --bg-color: #222;
            --text-color: #ddd;
        }}
        a:link {{ color: red; }}
        a:visited {{ color: #a8aeff; }}
        a:hover {{color: #a8aeff;}}
        a:active {{color: #a8aeff;}}
    }}
    </style>
</head>
<body>
    <div><h1>{}: {}</h1><h3>{}</h3>{}{}<hr><footer>{}</footer></div>
</body>
</html>"#,
        code.as_u16(),
        name,
        brief,
        detail,
        cause,
        footer.unwrap_or(SALVO_LINK)
    )
}

#[inline]
#[cfg(feature = "catcher-json")]
fn status_error_json(
    code: StatusCode,
    name: &str,
    brief: &str,
    detail: Option<&str>,
    cause: Option<&str>,
) -> String {
    #[derive(Serialize)]
    struct Data<'a> {
        error: Error<'a>,
    }
    #[derive(Serialize)]
    struct Error<'a> {
        code: u16,
        name: &'a str,
        brief: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cause: Option<&'a str>,
    }
    let data = Data {
        error: Error {
            code: code.as_u16(),
            name,
            brief,
            detail,
            cause,
        },
    };
    serde_json::to_string(&data).unwrap_or_default()
}

fn status_error_plain(
    code: StatusCode,
    name: &str,
    brief: &str,
    detail: Option<&str>,
    cause: Option<&str>,
) -> String {
    format!(
        "code: {}\n\nname: {}\n\nbrief: {}{}{}",
        code.as_u16(),
        name,
        brief,
        detail
            .map(|detail| format!("\n\ndetail: {detail}"))
            .unwrap_or_default(),
        cause
            .map(|cause| format!("\n\ncause: {cause}"))
            .unwrap_or_default(),
    )
}

#[cfg(feature = "catcher-xml")]
fn status_error_xml(
    code: StatusCode,
    name: &str,
    brief: &str,
    detail: Option<&str>,
    cause: Option<&str>,
) -> String {
    #[derive(Serialize)]
    struct Data<'a> {
        code: u16,
        name: &'a str,
        brief: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cause: Option<&'a str>,
    }

    let data = Data {
        code: code.as_u16(),
        name,
        brief,
        detail,
        cause,
    };
    serde_xml_rs::to_string(&data).unwrap_or_default()
}

/// Create bytes from `StatusError`.
///
/// You can use environment variable `SALVO_STATUS_ERROR` to control whether to
/// show `detail` and `cause` information in default error page.
///
/// force_detail: always show detail information in error page even in release mode.
/// debug_detail: only show detail information in error page in debug mode.
/// never_detail: never show detail information in error page.
///
/// force_cause: always show cause information in error page even in release mode.
/// debug_cause: only show cause information in error page in debug mode.
/// never_cause: never show cause information in error page.
///
/// For example:
///
/// ```sh
/// SALVO_STATUS_ERROR=force_cause,force_detail
/// ```
/// will always show `detail` and `cause` information in error page even in release mode.
///
/// By default, both `detail` and `cause` are hidden in all build profiles.
#[doc(hidden)]
#[inline]
#[must_use]
pub fn status_error_bytes(
    err: &StatusError,
    prefer_format: &Mime,
    footer: Option<&str>,
) -> (Mime, Bytes) {
    let format = if !SUPPORTED_FORMATS.contains(&prefer_format.subtype()) {
        #[cfg(feature = "catcher-html")]
        {
            mime::TEXT_HTML
        }
        #[cfg(not(feature = "catcher-html"))]
        {
            mime::TEXT_PLAIN
        }
    } else {
        prefer_format.clone()
    };

    let env_sets = &*PARSED_ENV_SETS;

    let detail = if !env_sets.contains("never_detail")
        && (env_sets.contains("force_detail")
            || (env_sets.contains("debug_detail") && cfg!(debug_assertions)))
    {
        err.detail.as_deref()
    } else {
        None
    };

    let cause = if !env_sets.contains("never_cause")
        && (env_sets.contains("force_cause")
            || (env_sets.contains("debug_cause") && cfg!(debug_assertions)))
    {
        err.cause.as_ref().map(|e| format!("{e:#?}"))
    } else {
        None
    };

    let content = match format.subtype().as_ref() {
        "plain" => status_error_plain(err.code, &err.name, &err.brief, detail, cause.as_deref()),
        #[cfg(feature = "catcher-json")]
        "json" => status_error_json(err.code, &err.name, &err.brief, detail, cause.as_deref()),
        #[cfg(feature = "catcher-xml")]
        "xml" => status_error_xml(err.code, &err.name, &err.brief, detail, cause.as_deref()),
        #[cfg(feature = "catcher-html")]
        "html" => status_error_html(
            err.code,
            &err.name,
            &err.brief,
            detail,
            cause.as_deref(),
            footer,
        ),
        _ => status_error_plain(err.code, &err.name, &err.brief, detail, cause.as_deref()),
    };
    #[cfg(not(feature = "catcher-html"))]
    let _ = footer;
    (format, Bytes::from(content))
}

static ERROR_MIME_TYPES: LazyLock<Vec<Mime>> = LazyLock::new(|| {
    let mut supported = Vec::new();
    #[cfg(feature = "catcher-html")]
    supported.push(mime::TEXT_HTML);
    #[cfg(feature = "catcher-json")]
    supported.push(mime::APPLICATION_JSON);
    #[cfg(feature = "catcher-xml")]
    supported.extend([
        "application/xml".parse::<Mime>().expect("static MIME"),
        mime::TEXT_XML,
    ]);
    supported.push(mime::TEXT_PLAIN);
    // UTF-8 variants let media parameters participate in range specificity.
    let utf8: Vec<Mime> = supported
        .iter()
        .filter_map(|mime| format!("{mime}; charset=utf-8").parse().ok())
        .collect();
    supported.extend(utf8);
    supported
});

#[doc(hidden)]
pub fn write_error_default(req: &Request, res: &mut Response, footer: Option<&str>) {
    let default = if cfg!(feature = "catcher-html") {
        mime::TEXT_HTML
    } else {
        mime::TEXT_PLAIN
    };
    let format = negotiate_accept_mime(req, &ERROR_MIME_TYPES).unwrap_or(default);
    crate::http::append_vary_header(res.headers_mut(), "accept");
    let (format, data) = if let ResBody::Error(body) = &res.body {
        status_error_bytes(body, &format, footer)
    } else {
        let status = res.status_code.unwrap_or(StatusCode::NOT_FOUND);
        status_error_bytes(
            &StatusError::from_code(status).unwrap_or_else(StatusError::internal_server_error),
            &format,
            footer,
        )
    };
    let content_type = format
        .to_string()
        .parse()
        .unwrap_or_else(|_| header::HeaderValue::from_static("text/plain; charset=utf-8"));
    res.headers_mut().insert(header::CONTENT_TYPE, content_type);
    let _ = res.write_body(data);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;
    use crate::test::{ResponseExt, TestClient};

    #[test]
    #[cfg(feature = "catcher-html")]
    fn formatted_cause_keeps_line_breaks_and_escapes_html() {
        let html = status_error_html(
            StatusCode::BAD_REQUEST,
            "error",
            "",
            None,
            Some("first\n<second>"),
            None,
        );
        assert!(html.contains("<pre>first\n&lt;second&gt;</pre>"));
    }

    #[test]
    fn status_error_formats_follow_features() {
        let error = StatusError::not_found().brief("missing resource");
        for (mime, enabled) in [
            (mime::TEXT_PLAIN, true),
            (mime::TEXT_HTML, cfg!(feature = "catcher-html")),
            (mime::APPLICATION_JSON, cfg!(feature = "catcher-json")),
            (
                "application/xml".parse().unwrap(),
                cfg!(feature = "catcher-xml"),
            ),
            (mime::IMAGE_PNG, false),
        ] {
            let (actual, body) = status_error_bytes(&error, &mime, None);
            let expected = if enabled {
                mime
            } else if cfg!(feature = "catcher-html") {
                mime::TEXT_HTML
            } else {
                mime::TEXT_PLAIN
            };
            assert_eq!(actual, expected);
            let body = std::str::from_utf8(&body).unwrap();
            assert!(body.contains("404"));
            assert!(body.contains("missing resource"));
            match actual.subtype() {
                mime::PLAIN => assert!(body.starts_with("code: 404")),
                mime::HTML => assert!(body.starts_with("<!DOCTYPE html>")),
                mime::JSON => {
                    let value: serde_json::Value = serde_json::from_str(body).unwrap();
                    assert_eq!(value["error"]["code"], 404);
                }
                mime::XML => assert!(body.contains("<code>404</code>")),
                _ => panic!("unexpected error format: {actual}"),
            }
        }
    }

    #[test]
    #[cfg(feature = "catcher-html")]
    fn test_status_error_html_escapes_content() {
        let html = status_error_html(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            "<script>alert(1)</script>",
            Some("a & b \"q\" 'x'"),
            None,
            None,
        );
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("a &amp; b &quot;q&quot; &#39;x&#39;"));
    }

    struct CustomError;
    impl Writer for CustomError {
        async fn write(self, _req: &mut Request, _depot: &mut Depot, res: &mut Response) {
            res.status_code = Some(StatusCode::INTERNAL_SERVER_ERROR);
            res.render("custom error");
        }
    }

    #[handler]
    async fn handle404(
        &self,
        _req: &Request,
        _depot: &Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        if res.status_code.is_none() || Some(StatusCode::NOT_FOUND) == res.status_code {
            res.render("Custom 404 Error Page");
            ctrl.skip_rest();
        }
    }

    #[tokio::test]
    async fn test_handle_error() {
        #[handler]
        async fn handle_custom() -> Result<(), CustomError> {
            Err(CustomError)
        }
        let router = Router::new().push(Router::with_path("custom").get(handle_custom));
        let service = Service::new(router);

        async fn access(service: &Service, name: &str) -> String {
            TestClient::get(format!("http://127.0.0.1:8698/{name}"))
                .send(service)
                .await
                .take_string()
                .await
                .unwrap()
        }

        assert_eq!(access(&service, "custom").await, "custom error");
    }

    #[tokio::test]
    async fn test_custom_catcher() {
        #[handler]
        async fn hello() -> &'static str {
            "Hello World"
        }
        let router = Router::new().get(hello);
        let service = Service::new(router).catcher(Catcher::default().hoop(handle404));

        async fn access(service: &Service, name: &str) -> String {
            TestClient::get(format!("http://127.0.0.1:8698/{name}"))
                .send(service)
                .await
                .take_string()
                .await
                .unwrap()
        }

        assert_eq!(access(&service, "notfound").await, "Custom 404 Error Page");
    }

    #[tokio::test]
    async fn catcher_reuses_cached_chain_and_invalidates_on_hoop_mutations() {
        let mut catcher = Catcher::default();
        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();
        res.status_code(StatusCode::NOT_FOUND);
        catcher
            .catch(&mut req, &mut depot, &mut res, crate::ConnCtrl::new())
            .await;

        let first_ptr = catcher.cached_chain.get().map(Arc::as_ptr).unwrap();

        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();
        res.status_code(StatusCode::NOT_FOUND);
        catcher
            .catch(&mut req, &mut depot, &mut res, crate::ConnCtrl::new())
            .await;
        assert_eq!(
            catcher.cached_chain.get().map(Arc::as_ptr).unwrap(),
            first_ptr
        );

        catcher.hoops_mut().push(Arc::new(handle404));
        assert!(catcher.cached_chain.get().is_none());

        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();
        res.status_code(StatusCode::NOT_FOUND);
        catcher
            .catch(&mut req, &mut depot, &mut res, crate::ConnCtrl::new())
            .await;
        assert!(catcher.cached_chain.get().is_some());
        assert_eq!(catcher.hoops().len(), 1);
    }

    #[cfg(feature = "rfc9457")]
    #[tokio::test]
    async fn test_problem_goal() {
        #[handler]
        async fn fail() -> StatusError {
            StatusError::bad_request().brief("invalid request")
        }

        let service =
            Service::new(Router::new().get(fail)).catcher(Catcher::new(ProblemGoal::new()));
        let mut response = TestClient::get("http://127.0.0.1:8698/")
            .send(&service)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&header::HeaderValue::from_static(
                "application/problem+json"
            ))
        );
        assert_eq!(
            response.take_json::<serde_json::Value>().await.unwrap(),
            serde_json::json!({
                "type": "about:blank",
                "title": "Bad Request",
                "status": 400,
                "detail": "invalid request"
            })
        );
    }
}
