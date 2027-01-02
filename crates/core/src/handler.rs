//! Handler abstractions for processing [`Request`] values.
//!
//! A middleware is also a [`Handler`]. Middleware can inspect or modify the request,
//! share state through [`Depot`], write to [`Response`], or stop the remaining handler
//! chain with [`FlowCtrl::skip_rest`].
//!
//! Middleware is added with [`Router::hoop`](crate::routing::Router::hoop).
//! Middleware attached to a router applies to that router and all of its descendants.
//!
//! ## Macro `#[handler]`
//!
//! `#[handler]` keeps handlers concise while still allowing Salvo to inject any
//! request context the function asks for.
//!
//! Add it to a function to make that function implement [`Handler`]:
//!
//! ```
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn hello() -> &'static str {
//!     "hello world!"
//! }
//! ```
//!
//! Deprecated handlers retain caller-facing deprecation diagnostics:
//!
//! ```compile_fail
//! #![allow(deprecated)]
//! use salvo_core::handler;
//! #[handler]
//! #[deprecated(note = "use the replacement handler")]
//! fn old() -> &'static str { "old" }
//! #[deny(deprecated)]
//! fn caller() { let _handler = old; }
//! ```
//!
//! This is equivalent to:
//!
//! ```
//! use salvo_core::prelude::*;
//!
//! #[allow(non_camel_case_types)]
//! struct hello;
//!
//! #[async_trait]
//! impl Handler for hello {
//!     async fn handle(
//!         &self,
//!         _req: &mut Request,
//!         _depot: &mut Depot,
//!         res: &mut Response,
//!         _ctrl: &mut FlowCtrl,
//!     ) {
//!         res.render(Text::Plain("hello world!"));
//!     }
//! }
//! ```
//!
//! With `#[handler]`, the code becomes much simpler:
//!
//! - No need to manually add `#[async_trait]`.
//! - Unused context parameters can be omitted.
//! - Required parameters can be listed in any supported order.
//! - Return values that implement [`Writer`](crate::writing::Writer) or
//!   [`Scribe`](crate::writing::Scribe) can be returned directly.
//! - A handler can request [`ConnCtrl`](crate::ConnCtrl) to gracefully shut down or immediately
//!   abort the transport connection.
//!
//! ```
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn disconnect(conn: &mut ConnCtrl) {
//!     conn.abort();
//! }
//! ```
//!
//! Parameters and locals can share the handler's name. Inside the function,
//! use `Self` to refer to the handler value, even when there is no local
//! binding with that name. Generic handlers use `Self::new()`.
//!
//! ```
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn list() -> &'static str {
//!     let _handler = Self;
//!     let list = "items";
//!     list
//! }
//!
//! let _router = Router::new().get(list);
//! ```
//!
//! `#[handler]` can also be added to an `impl` block. In that form, the `handle`
//! method becomes the [`Handler::handle`] implementation for the struct:
//!
//! ```
//! use salvo_core::prelude::*;
//!
//! struct Hello;
//!
//! #[handler]
//! impl Hello {
//!     async fn handle(&self, res: &mut Response) {
//!         res.render(Text::Plain("hello world!"));
//!     }
//! }
//! ```
//!
//! ## Handle errors
//!
//! A Salvo handler can return `Result<T, E>` when both `T` and `E` can be written
//! to the response.
//!
//! When the `anyhow` feature is enabled, `anyhow::Error` can be returned from a
//! handler and is rendered as `500 Internal Server Error`.
//!
//! Custom error types can implement [`Writer`](crate::writing::Writer) to control the generated
//! response:
//!
//! ```ignore
//! use anyhow::anyhow;
//! use salvo_core::prelude::*;
//!
//! struct CustomError;
//! impl Writer for CustomError {
//!     async fn write(self, _req: &mut Request, _depot: &mut Depot, res: &mut Response) {
//!         res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
//!         res.render("custom error");
//!     }
//! }
//!
//! #[handler]
//! async fn handle_anyhow() -> Result<(), anyhow::Error> {
//!     Err(anyhow::anyhow!("anyhow error"))
//! }
//! #[handler]
//! async fn handle_custom() -> Result<(), CustomError> {
//!     Err(CustomError)
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let router = Router::new()
//!         .push(Router::new().path("anyhow").get(handle_anyhow))
//!         .push(Router::new().path("custom").get(handle_custom));
//!     let acceptor = TcpListener::new("127.0.0.1:8698").bind().await;
//!     Server::new(acceptor).serve(router).await;
//! }
//! ```
//!
//! ## Implement Handler trait directly
//!
//! Implement [`Handler`] directly when a type needs to own configuration or when
//! the handler logic cannot be expressed cleanly as a function.
//!
//! ```
//! use salvo_core::hyper::body::Body;
//! use salvo_core::prelude::*;
//!
//! pub struct MaxSizeHandler(u64);
//!
//! #[async_trait]
//! impl Handler for MaxSizeHandler {
//!     async fn handle(
//!         &self,
//!         req: &mut Request,
//!         _depot: &mut Depot,
//!         res: &mut Response,
//!         ctrl: &mut FlowCtrl,
//!     ) {
//!         if let Some(upper) = req.body().size_hint().upper() {
//!             if upper > self.0 {
//!                 res.render(StatusError::payload_too_large());
//!                 ctrl.skip_rest();
//!             }
//!         }
//!     }
//! }
//! ```
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use crate::http::StatusCode;
use crate::{Depot, FlowCtrl, Request, Response, async_trait};

/// Processes a request and writes to a response.
///
/// View [module level documentation](index.html) for more details.
#[async_trait]
pub trait Handler: Send + Sync + 'static {
    #[doc(hidden)]
    fn type_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<Self>()
    }
    /// Optional type-erased metadata supplied by generated handlers.
    #[doc(hidden)]
    fn type_data(&self) -> Option<&(dyn ::std::any::Any + Send + Sync)> {
        None
    }

    #[doc(hidden)]
    fn type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
    /// Handles one HTTP request.
    #[must_use = "handle future must be used"]
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    );

    /// Wrap to `ArcHandler`.
    #[inline]
    fn arc(self) -> ArcHandler
    where
        Self: Sized,
    {
        ArcHandler(Arc::new(self))
    }

    /// Wraps this handler in a [`HoopedHandler`].
    #[inline]
    fn hooped(self) -> HoopedHandler
    where
        Self: Sized,
    {
        HoopedHandler::new(self)
    }

    /// Hoop this handler with middleware.
    #[inline]
    fn hoop<H: Handler>(self, hoop: H) -> HoopedHandler
    where
        Self: Sized,
    {
        HoopedHandler::new(self).hoop(hoop)
    }

    /// Hoop this handler with middleware.
    ///
    /// This middleware is only effective when the filter returns `true`.
    ///
    /// # Security
    ///
    /// When filtering by path for authentication or access control, inspect
    /// [`Request::normalized_path`] rather than raw `req.uri().path()` so
    /// percent-encoded dot-segments (such as `/public/%2e%2e/admin`) match the
    /// same target path that [`Router`](crate::routing::Router) dispatches.
    #[inline]
    fn hoop_when<H, F>(self, hoop: H, filter: F) -> HoopedHandler
    where
        Self: Sized,
        H: Handler,
        F: Fn(&Request, &Depot) -> bool + Send + Sync + 'static,
    {
        HoopedHandler::new(self).hoop_when(hoop, filter)
    }
}

/// A handler that wraps another [Handler] to enable it to be cloneable.
#[derive(Clone)]
pub struct ArcHandler(Arc<dyn Handler>);
impl Debug for ArcHandler {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArcHandler")
            .field("inner", &self.0.type_name())
            .finish()
    }
}

#[async_trait]
impl Handler for ArcHandler {
    fn type_id(&self) -> std::any::TypeId {
        self.0.type_id()
    }

    fn type_data(&self) -> Option<&(dyn ::std::any::Any + Send + Sync)> {
        self.0.type_data()
    }

    fn type_name(&self) -> &'static str {
        self.0.type_name()
    }

    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        self.0.handle(req, depot, res, ctrl).await
    }
}

#[doc(hidden)]
#[derive(Debug)]
pub struct EmptyHandler;
#[async_trait]
impl Handler for EmptyHandler {
    async fn handle(
        &self,
        _req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        res.status_code(StatusCode::OK);
    }
}

/// An empty implementation of `Handler`.
///
/// `EmptyHandler` does nothing except setting the [`Response`] status to [`StatusCode::OK`]; it
/// just marks the end of a handler chain when no handler is set.
#[must_use]
pub fn empty() -> EmptyHandler {
    EmptyHandler
}

#[doc(hidden)]
#[non_exhaustive]
pub struct WhenHoop<H, F> {
    pub inner: H,
    pub filter: F,
}

impl<H: Debug, F: Debug> Debug for WhenHoop<H, F> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("WhenHoop")
            .field("inner", &self.inner)
            .field("filter", &self.filter)
            .finish()
    }
}

impl<H, F> WhenHoop<H, F> {
    pub fn new(inner: H, filter: F) -> Self {
        Self { inner, filter }
    }
}
#[async_trait]
impl<H, F> Handler for WhenHoop<H, F>
where
    H: Handler,
    F: Fn(&Request, &Depot) -> bool + Send + Sync + 'static,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        if (self.filter)(req, depot) {
            self.inner.handle(req, depot, res, ctrl).await;
        } else {
            ctrl.call_next(req, depot, res).await;
        }
    }
}

/// `Skipper` is used to check if the request should be skipped.
///
/// `Skipper` is used in many middlewares.
///
/// # Security
///
/// Avoid matching raw `req.uri().path()` prefixes when skipping authentication,
/// CSRF, or rate-limiting middleware: [`Router`](crate::routing::Router) decodes
/// percent-encoded segments and resolves `..` dot-segments during dispatch, so a
/// request like `/public/%2e%2e/admin` has raw path `/public/%2e%2e/admin` while
/// routing to `/admin`. Use [`Request::normalized_path`] instead (returning
/// `false` when `normalized_path()` is `None`).
pub trait Skipper: Send + Sync + 'static {
    /// Check if the request should be skipped.
    fn skipped(&self, req: &mut Request, depot: &Depot) -> bool;
}
impl<F> Skipper for F
where
    F: Fn(&mut Request, &Depot) -> bool + Send + Sync + 'static,
{
    fn skipped(&self, req: &mut Request, depot: &Depot) -> bool {
        self(req, depot)
    }
}

/// Handler that wrap [`Handler`] to let it use middlewares.
#[non_exhaustive]
pub struct HoopedHandler {
    inner: Arc<dyn Handler>,
    hoops: Vec<Arc<dyn Handler>>,
}

impl Clone for HoopedHandler {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            hoops: self.hoops.clone(),
        }
    }
}

impl Debug for HoopedHandler {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("HoopedHandler")
            .field("inner", &self.inner.type_name())
            .field("hoops.len", &self.hoops.len())
            .finish()
    }
}

impl HoopedHandler {
    /// Creates a new `HoopedHandler`.
    pub fn new<H: Handler>(inner: H) -> Self {
        Self {
            inner: Arc::new(inner),
            hoops: vec![],
        }
    }

    /// Get a reference to the middlewares attached to this handler.
    #[inline]
    #[must_use]
    pub fn hoops(&self) -> &Vec<Arc<dyn Handler>> {
        &self.hoops
    }
    /// Get a mutable reference to the middlewares attached to this handler.
    #[inline]
    pub fn hoops_mut(&mut self) -> &mut Vec<Arc<dyn Handler>> {
        &mut self.hoops
    }

    /// Add a handler as middleware. It will run before this handler.
    #[inline]
    #[must_use]
    pub fn hoop<H: Handler>(mut self, hoop: H) -> Self {
        self.hoops.push(Arc::new(hoop));
        self
    }

    /// Add a handler as middleware. It runs this middleware only when the filter returns `true`.
    #[inline]
    #[must_use]
    pub fn hoop_when<H, F>(mut self, hoop: H, filter: F) -> Self
    where
        H: Handler,
        F: Fn(&Request, &Depot) -> bool + Send + Sync + 'static,
    {
        self.hoops.push(Arc::new(WhenHoop::new(hoop, filter)));
        self
    }
}
#[async_trait]
impl Handler for HoopedHandler {
    fn type_id(&self) -> std::any::TypeId {
        self.inner.type_id()
    }

    fn type_data(&self) -> Option<&(dyn ::std::any::Any + Send + Sync)> {
        self.inner.type_data()
    }

    fn type_name(&self) -> &'static str {
        self.inner.type_name()
    }

    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        ctrl.splice_at_cursor(&self.hoops, self.inner.clone());
        ctrl.call_next(req, depot, res).await;
    }
}

/// `none_skipper` skips nothing.
///
/// It can be used as default `Skipper` in middleware.
pub fn none_skipper(_req: &mut Request, _depot: &Depot) -> bool {
    false
}

/// Normalization-aware, fail-closed path [`Skipper`] for security middlewares
/// (authentication, CSRF, rate limiting, etc.).
///
/// Unlike ad-hoc raw `req.uri().path().starts_with(...)` checks, [`PathSkipper`]
/// evaluates patterns exclusively against [`Request::normalized_path`]:
///
/// - **Path-traversal / encoding alignment**: `/public/%2e%2e/admin` and
///   `/%70%75%62%6c%69%63/%2e%2e/admin` normalize to `/admin`, so a `.skip_prefix("/public")` rule
///   does **not** skip security middleware on requests that route to `/admin`.
/// - **Segment-boundary prefix matching**: `.skip_prefix("/public")` matches `/public`, `/public/`,
///   and `/public/logo.png`, while **never** matching sibling prefixes such as `/public-admin`.
/// - **Fail-closed on malformed paths**: When [`Request::normalized_path`] returns `None` (e.g.
///   `%00` NUL bytes, raw `\`, or invalid UTF-8 percent-escapes), [`Skipper::skipped`] returns
///   `false` so security middleware is never bypassed.
#[derive(Clone, Debug, Default)]
pub struct PathSkipper {
    exact: Vec<String>,
    prefixes: Vec<String>,
}

impl PathSkipper {
    /// Creates an empty [`PathSkipper`] that skips no requests.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn normalize_pattern(pattern: &str) -> Option<String> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed == "*" {
            return Some("*".to_owned());
        }
        let with_slash;
        let candidate = if trimmed.starts_with('/') {
            trimmed
        } else {
            with_slash = format!("/{trimmed}");
            with_slash.as_str()
        };
        crate::routing::normalize_request_path(candidate).map(|cow| cow.into_owned())
    }

    /// Skips requests whose normalized path equals `path` (for example `"/healthz"`).
    ///
    /// Invalid patterns containing NUL bytes, backslashes, or invalid UTF-8 percent-escapes
    /// are ignored with a warning so misconfiguration fails closed.
    #[must_use]
    pub fn skip_exact(mut self, path: impl AsRef<str>) -> Self {
        match Self::normalize_pattern(path.as_ref()) {
            Some(norm) => {
                if !self.exact.contains(&norm) {
                    self.exact.push(norm);
                }
            }
            None => {
                tracing::warn!(
                    pattern = path.as_ref(),
                    "ignoring invalid PathSkipper::skip_exact pattern"
                );
            }
        }
        self
    }

    /// Skips requests whose normalized path equals `prefix` or lies beneath `prefix/` on a
    /// path-segment boundary (for example `"/public"` matches `"/public"` and
    /// `"/public/assets/app.js"`, but not `"/public-admin"`).
    ///
    /// Invalid patterns containing NUL bytes, backslashes, or invalid UTF-8 percent-escapes
    /// are ignored with a warning so misconfiguration fails closed.
    #[must_use]
    pub fn skip_prefix(mut self, prefix: impl AsRef<str>) -> Self {
        match Self::normalize_pattern(prefix.as_ref()) {
            Some(norm) if norm != "*" => {
                if !self.prefixes.contains(&norm) {
                    self.prefixes.push(norm);
                }
            }
            _ => {
                tracing::warn!(
                    pattern = prefix.as_ref(),
                    "ignoring invalid PathSkipper::skip_prefix pattern"
                );
            }
        }
        self
    }

    /// Checks whether a request matches any configured exact or prefix skip rule.
    #[must_use]
    pub fn matches(&self, req: &Request) -> bool {
        let Some(norm) = req.normalized_path() else {
            return false;
        };
        let norm = norm.as_ref();
        if self.exact.iter().any(|exact| exact == norm) {
            return true;
        }
        self.prefixes.iter().any(|prefix| {
            if prefix == "/" {
                norm.starts_with('/')
            } else {
                norm == prefix
                    || (norm.starts_with(prefix.as_str())
                        && norm.as_bytes().get(prefix.len()) == Some(&b'/'))
            }
        })
    }
}

impl Skipper for PathSkipper {
    #[inline]
    fn skipped(&self, req: &mut Request, _depot: &Depot) -> bool {
        self.matches(req)
    }
}

macro_rules! handler_tuple_impls {
    ($(
        $Tuple:tt {
            $(($idx:tt) -> $T:ident,)+
        }
    )+) => {$(
        #[async_trait::async_trait]
        impl<$($T,)+> Handler for ($($T,)+) where $($T: Handler,)+
        {
            async fn handle(&self, req: &mut Request, depot: &mut Depot, res: &mut Response, ctrl: &mut FlowCtrl) {
                $(
                    if ctrl.call_handler(&self.$idx, req, depot, res).await {
                        return;
                    }
                )+
            }
        })+
    }
}
macro_rules! skipper_tuple_impls {
    ($(
        $Tuple:tt {
            $(($idx:tt) -> $T:ident,)+
        }
    )+) => {$(
        impl<$($T,)+> Skipper for ($($T,)+) where $($T: Skipper,)+
        {
            fn skipped(&self, req: &mut Request, depot: &Depot) -> bool {
                $(
                    if self.$idx.skipped(req, depot) {
                        return true;
                    }
                )+
                false
            }
        })+
    }
}

crate::for_each_tuple!(handler_tuple_impls);
crate::for_each_tuple!(skipper_tuple_impls);

#[cfg(test)]
mod tests {
    use salvo_macros::handler;

    use super::*;
    use crate::Response;
    use crate::http::StatusCode;
    use crate::test::{ResponseExt, TestClient};

    #[tokio::test]
    async fn test_empty_handler() {
        let res = TestClient::get("http://127.0.0.1:8698/")
            .send(empty())
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
    }

    #[tokio::test]
    async fn test_arc_handler() {
        #[handler]
        async fn hello(res: &mut Response) {
            res.status_code(StatusCode::OK);
            res.render("hello");
        }
        let mut res = TestClient::get("http://127.0.0.1:8698/")
            .send(hello.arc())
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(res.take_string().await.unwrap(), "hello");
    }

    #[test]
    fn test_hooped_handler_without_type_parameter() {
        #[handler]
        async fn hello(res: &mut Response) {
            res.status_code(StatusCode::OK);
            res.render("hello");
        }

        let _handler: HoopedHandler = hello.hooped();
    }

    #[tokio::test]
    async fn tuple_handler_short_circuits_nested_success_without_skipping_around_delegation() {
        #[handler]
        async fn around(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            res.status_code(StatusCode::OK);
            ctrl.call_next(req, depot, res).await;
        }

        #[handler]
        async fn early_success() -> StatusCode {
            StatusCode::NO_CONTENT
        }

        #[handler]
        async fn header_only(res: &mut Response) {
            res.headers_mut()
                .insert("x-tuple", http::HeaderValue::from_static("ran"));
        }

        #[handler]
        async fn goal() -> StatusCode {
            StatusCode::CREATED
        }

        let router = crate::Router::new()
            .push(
                crate::Router::with_path("early")
                    .hoop(((early_success, header_only), header_only))
                    .get(goal),
            )
            .push(crate::Router::with_path("around").get((around, header_only)));
        let service = crate::Service::new(router);

        let early = TestClient::get("http://localhost/early")
            .send(&service)
            .await;
        assert_eq!(early.status_code, Some(StatusCode::NO_CONTENT));
        assert!(!early.headers().contains_key("x-tuple"));

        let delegated = TestClient::get("http://localhost/around")
            .send(&service)
            .await;
        assert_eq!(delegated.status_code, Some(StatusCode::OK));
        assert_eq!(delegated.headers()["x-tuple"], "ran");
    }

    #[tokio::test]
    async fn tuple_handler_respects_cease_and_catcher_flows() {
        #[handler]
        async fn stop_early(res: &mut Response, ctrl: &mut FlowCtrl) {
            res.render("stopped");
            ctrl.cease();
        }
        #[handler]
        async fn should_not_run(res: &mut Response) {
            res.render("-unexpected");
        }
        #[handler]
        async fn catcher_step_a(res: &mut Response) {
            res.render("custom-404");
        }
        #[handler]
        async fn catcher_step_b(res: &mut Response) {
            res.headers_mut()
                .insert("x-caught", http::HeaderValue::from_static("1"));
        }

        let service =
            crate::Service::new(crate::Router::with_path("stop").get((stop_early, should_not_run)))
                .catcher(crate::catcher::Catcher::default().hoop((catcher_step_a, catcher_step_b)));

        let mut res = TestClient::get("http://127.0.0.1:8698/stop")
            .send(&service)
            .await;
        assert_eq!(res.take_string().await.unwrap(), "stopped");

        let mut res404 = TestClient::get("http://127.0.0.1:8698/missing")
            .send(&service)
            .await;
        assert_eq!(res404.status_code, Some(StatusCode::NOT_FOUND));
        assert_eq!(res404.headers().get("x-caught").unwrap(), "1");
        assert_eq!(res404.take_string().await.unwrap(), "custom-404");
    }

    #[test]
    fn path_skipper_prevents_dot_segment_and_prefix_collision_bypasses_and_fails_closed() {
        let skipper = PathSkipper::new()
            .skip_exact("healthz")
            .skip_prefix("/public/")
            .skip_prefix("/bad\\pattern");
        let depot = Depot::new();

        for allowed_skip in [
            "/healthz",
            "/healthz/",
            "/%68%65%61%6c%74%68%7a",
            "/public",
            "/public/",
            "/public/assets/logo.png",
            "/public/sub/../assets/logo.png",
        ] {
            let mut req = Request::new();
            *req.uri_mut() = allowed_skip.parse().unwrap();
            assert!(
                skipper.skipped(&mut req, &depot),
                "expected skip for {allowed_skip}"
            );
        }

        for must_not_skip in [
            "/admin",
            "/public/../admin",
            "/public/%2e%2e/admin",
            "/public/%2E%2E/admin",
            "/public-admin",
            "/public-admin/users",
            "/healthz/sub",
            "/public/%00/logo.png",
            "/public/%ff/logo.png",
            "*",
        ] {
            let mut req = Request::new();
            *req.uri_mut() = must_not_skip.parse().unwrap();
            assert!(
                !skipper.skipped(&mut req, &depot),
                "must NOT skip security middleware for {must_not_skip}"
            );
        }
    }
}
