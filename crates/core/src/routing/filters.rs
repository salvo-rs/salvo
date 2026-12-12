//! Filter module
//!
//! This module provides filters for routing requests based on various criteria
//! such as uri scheme, hostname, port, path, and HTTP method.

mod opts;
mod others;
mod path;

use std::fmt::{self, Debug, Formatter};

pub use others::*;
pub use path::*;

use self::opts::*;
use crate::async_trait;
use crate::http::uri::Scheme;
use crate::http::{Method, Request};
use crate::routing::PathState;

/// Structured description of a [`Filter`], used by `Router`'s `Debug`
/// implementation and by `salvo-oapi` to introspect a routing tree.
///
/// Each built-in filter overrides [`Filter::info`] to return the matching
/// variant. Custom filters fall back to [`FilterInfo::Other`] with the
/// implementing type's name. Returning structured data instead of relying on
/// the `Debug` string format keeps consumers from breaking when a filter's
/// `Debug` representation changes.
#[derive(Clone, Debug)]
pub enum FilterInfo {
    /// Path pattern (raw, unparsed) of a [`PathFilter`].
    Path(String),
    /// HTTP method matched by a [`MethodFilter`].
    Method(Method),
    /// URI scheme matched by a [`SchemeFilter`].
    Scheme(Scheme),
    /// Host name matched by a [`HostFilter`].
    Host(String),
    /// Port matched by a [`PortFilter`].
    Port(u16),
    /// Catch-all for filter types that do not expose structured info — typically
    /// composite filters (`And`, `Or`, `AndThen`, `OrElse`), `FnFilter`, or
    /// user-defined filters. Carries the implementor's type name.
    Other(&'static str),
}

/// Trait for filter request.
///
/// View [module level documentation](../index.html) for more details.

#[async_trait]
pub trait Filter: Debug + Send + Sync + 'static {
    #[doc(hidden)]
    fn type_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<Self>()
    }
    #[doc(hidden)]
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
    #[doc(hidden)]
    fn type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Returns the path template with constraints removed and named wildcards
    /// expressed as ordinary parameters. Filters with no template return None.
    fn path_template(&self) -> Option<&str> {
        None
    }

    /// Returns a structured description of what this filter matches.
    ///
    /// The default returns [`FilterInfo::Other`] with the implementing type's
    /// name. Built-in filters override this to expose typed data so that
    /// downstream code (router debug printing, OpenAPI introspection) does
    /// not have to scrape the [`Debug`] output.
    fn info(&self) -> FilterInfo {
        FilterInfo::Other(self.type_name())
    }

    #[doc(hidden)]
    fn collect_methods(&self, _methods: &mut Vec<Method>) {}

    /// Probe a built-in filter with a hypothetical method without changing the
    /// request. `None` means opaque, not a failed match: an `or` must not fall
    /// through an unknown first branch. Probing must never replay arbitrary
    /// callbacks or authorization checks.
    #[doc(hidden)]
    async fn filter_for_method(
        &self,
        _req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<bool> {
        None
    }

    /// Whether [`Self::filter_for_method_sync`] is guaranteed to return `Some(...)`
    /// without needing async fallback.
    #[doc(hidden)]
    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        false
    }

    /// Synchronous fast path for [`Self::filter_for_method`].
    ///
    /// Returns `Some(probe_result)` when probing can complete without allocating
    /// a boxed future, or `None` when [`Self::filter_for_method`] must be awaited.
    #[doc(hidden)]
    #[inline]
    fn filter_for_method_sync(
        &self,
        _req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<Option<bool>> {
        None
    }

    /// Whether [`Self::filter_sync`] is guaranteed to return `Some(bool)` without
    /// falling back to [`Self::filter`].
    ///
    /// Composite filters (`And`, `Or`, `AndThen`, `OrElse`) check this before
    /// running synchronous children so side-effectful synchronous filters are
    /// never executed twice when a sibling requires async evaluation.
    #[doc(hidden)]
    #[inline]
    fn can_filter_sync(&self) -> bool {
        false
    }

    /// Synchronously evaluate this filter when possible.
    ///
    /// Built-in filters override this method (and [`Self::can_filter_sync`]) so
    /// [`Router`](crate::routing::Router) can match requests without allocating
    /// per-filter futures. Custom asynchronous filters keep the default `None`,
    /// causing the router to fall back to [`Self::filter`].
    #[inline]
    fn filter_sync(&self, _req: &mut Request, _path: &mut PathState<'_>) -> Option<bool> {
        None
    }

    /// Whether [`Self::filter_head_fallback_sync`] is guaranteed to return `Some(bool)`
    /// without falling back to [`Self::filter_head_fallback`].
    #[doc(hidden)]
    #[inline]
    fn can_filter_head_fallback_sync(&self) -> bool {
        self.can_filter_sync()
    }

    /// Synchronously evaluate this filter during HTTP `HEAD` -> `GET` fallback routing.
    #[doc(hidden)]
    #[inline]
    fn filter_head_fallback_sync(
        &self,
        req: &mut Request,
        path: &mut PathState<'_>,
    ) -> Option<bool> {
        self.filter_sync(req, path)
    }

    /// Asynchronously evaluate this filter during HTTP `HEAD` -> `GET` fallback routing.
    #[doc(hidden)]
    #[inline]
    async fn filter_head_fallback(&self, req: &mut Request, path: &mut PathState<'_>) -> bool {
        match self.filter_sync(req, path) {
            Some(matched) => matched,
            None => self.filter(req, path).await,
        }
    }
    /// Create a new filter use `And` filter.
    ///
    /// Restores path matching state if either filter fails. Mutations to the
    /// request itself are not rolled back.
    #[inline]
    fn and<F>(self, other: F) -> And<Self, F>
    where
        Self: Sized,
        F: Filter + Send + Sync,
    {
        And {
            first: self,
            second: other,
        }
    }

    /// Create a new filter use `Or` filter.
    ///
    /// Restores path matching state before trying the second alternative and
    /// when neither alternative matches. Request mutations are not rolled back.
    #[inline]
    fn or<F>(self, other: F) -> Or<Self, F>
    where
        Self: Sized,
        F: Filter + Send + Sync,
    {
        Or {
            first: self,
            second: other,
        }
    }

    /// Create a new filter use `AndThen` filter.
    ///
    /// Restores path matching state if the filter or callback fails.
    #[inline]
    fn and_then<F>(self, fun: F) -> AndThen<Self, F>
    where
        Self: Sized,
        F: for<'a> Fn(&mut Request, &mut PathState<'a>) -> bool + Send + Sync + 'static,
    {
        AndThen {
            filter: self,
            callback: fun,
        }
    }

    /// Create a new filter use `OrElse` filter.
    ///
    /// The callback starts with the original path matching state after a failed
    /// filter. A failed callback also restores that state.
    #[inline]
    fn or_else<F>(self, fun: F) -> OrElse<Self, F>
    where
        Self: Sized,
        F: for<'a> Fn(&mut Request, &mut PathState<'a>) -> bool + Send + Sync + 'static,
    {
        OrElse {
            filter: self,
            callback: fun,
        }
    }

    /// Filter `Request` and returns false or true.
    async fn filter(&self, req: &mut Request, path: &mut PathState<'_>) -> bool;
}

/// `FnFilter` accepts a function as its parameter, using this function to filter requests.
#[derive(Copy, Clone)]
#[allow(missing_debug_implementations)]
pub struct FnFilter<F>(pub F);

#[async_trait]
impl<F> Filter for FnFilter<F>
where
    F: for<'a> Fn(&mut Request, &mut PathState<'a>) -> bool + Send + Sync + 'static,
{
    #[inline]
    fn can_filter_for_method_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_for_method_sync(
        &self,
        _req: &mut Request,
        _state: &mut PathState<'_>,
        _method: &Method,
    ) -> Option<Option<bool>> {
        Some(None)
    }

    #[inline]
    fn can_filter_sync(&self) -> bool {
        true
    }

    #[inline]
    fn filter_sync(&self, req: &mut Request, path: &mut PathState<'_>) -> Option<bool> {
        Some(self.0(req, path))
    }

    #[inline]
    async fn filter(&self, req: &mut Request, path: &mut PathState<'_>) -> bool {
        self.0(req, path)
    }
}

impl<F> fmt::Debug for FnFilter<F> {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "fn:fn")
    }
}

/// Filter request by uri scheme.
#[inline]
#[must_use]
pub fn scheme(scheme: Scheme) -> SchemeFilter {
    SchemeFilter::new(scheme)
}

/// Filter request by uri hostname.
#[inline]
pub fn host(host: impl Into<String>) -> HostFilter {
    HostFilter::new(host)
}

/// Filter request by uri port.
#[inline]
#[must_use]
pub fn port(port: u16) -> PortFilter {
    PortFilter::new(port)
}

/// Filter request use `PathFilter`.
///
/// Invalid path patterns are logged and converted into a filter that never matches.
/// Use [`try_path`] to handle malformed patterns explicitly.
#[inline]
pub fn path(path: impl Into<String>) -> PathFilter {
    PathFilter::new(path)
}

/// Try building a `PathFilter`.
///
/// # Errors
///
/// Returns an error when the path pattern is malformed.
#[inline]
pub fn try_path(path: impl Into<String>) -> Result<PathFilter, String> {
    PathFilter::try_new(path)
}
/// Filter request, only allow get method.
#[inline]
#[must_use]
pub fn get() -> MethodFilter {
    MethodFilter(Method::GET)
}
/// Filter request, only allow head method.
#[inline]
#[must_use]
pub fn head() -> MethodFilter {
    MethodFilter(Method::HEAD)
}
/// Filter request, only allow options method.
#[inline]
#[must_use]
pub fn options() -> MethodFilter {
    MethodFilter(Method::OPTIONS)
}
/// Filter request, only allow post method.
#[inline]
#[must_use]
pub fn post() -> MethodFilter {
    MethodFilter(Method::POST)
}
/// Filter request, only allow patch method.
#[inline]
#[must_use]
pub fn patch() -> MethodFilter {
    MethodFilter(Method::PATCH)
}
/// Filter request, only allow put method.
#[inline]
#[must_use]
pub fn put() -> MethodFilter {
    MethodFilter(Method::PUT)
}

/// Filter requests, only allowing the QUERY method.
///
/// QUERY is a safe, idempotent method that can carry request content. It is useful when the
/// description of a query is too large or complex to encode in the request URI.
#[inline]
#[must_use]
pub fn query() -> MethodFilter {
    MethodFilter(Method::QUERY)
}

/// Filter request, only allow delete method.
#[inline]
#[must_use]
pub fn delete() -> MethodFilter {
    MethodFilter(Method::DELETE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_methods() {
        assert_eq!(get(), MethodFilter(Method::GET));
        assert_eq!(head(), MethodFilter(Method::HEAD));
        assert_eq!(options(), MethodFilter(Method::OPTIONS));
        assert_eq!(post(), MethodFilter(Method::POST));
        assert_eq!(patch(), MethodFilter(Method::PATCH));
        assert_eq!(put(), MethodFilter(Method::PUT));
        assert_eq!(query(), MethodFilter(Method::QUERY));
        assert_eq!(delete(), MethodFilter(Method::DELETE));
    }

    #[tokio::test]
    async fn test_opts() {
        fn has_one(_req: &mut Request, path: &mut PathState<'_>) -> bool {
            path.parts().any(|part| part == "one")
        }
        fn has_two(_req: &mut Request, path: &mut PathState<'_>) -> bool {
            path.parts().any(|part| part == "two")
        }

        let one_filter = FnFilter(has_one);
        let two_filter = FnFilter(has_two);

        let mut req = Request::default();
        let mut path_state = PathState::from_borrowed_path("http://localhost/one");
        assert!(one_filter.filter(&mut req, &mut path_state).await);
        assert!(!two_filter.filter(&mut req, &mut path_state).await);
        assert!(
            one_filter
                .or_else(has_two)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            one_filter
                .or(two_filter)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            !one_filter
                .and_then(has_two)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            !one_filter
                .and(two_filter)
                .filter(&mut req, &mut path_state)
                .await
        );

        let mut path_state = PathState::from_borrowed_path("http://localhost/one/two");
        assert!(one_filter.filter(&mut req, &mut path_state).await);
        assert!(two_filter.filter(&mut req, &mut path_state).await);
        assert!(
            one_filter
                .or_else(has_two)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            one_filter
                .or(two_filter)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            one_filter
                .and_then(has_two)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            one_filter
                .and(two_filter)
                .filter(&mut req, &mut path_state)
                .await
        );

        let mut path_state = PathState::from_borrowed_path("http://localhost/two");
        assert!(!one_filter.filter(&mut req, &mut path_state).await);
        assert!(two_filter.filter(&mut req, &mut path_state).await);
        assert!(
            one_filter
                .or_else(has_two)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            one_filter
                .or(two_filter)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            !one_filter
                .and_then(has_two)
                .filter(&mut req, &mut path_state)
                .await
        );
        assert!(
            !one_filter
                .and(two_filter)
                .filter(&mut req, &mut path_state)
                .await
        );
    }
}
