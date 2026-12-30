use std::fmt::Debug;
use std::str::FromStr;
use std::sync::Arc;

use salvo_core::http::header::{self, HeaderName, HeaderValue};
use salvo_core::{Depot, Request};

use super::inner::HeaderValueInner;
use super::{Any, CorsError, WILDCARD, separated_by_commas};

/// Holds configuration for how to set the [`Access-Control-Allow-Headers`][mdn] header.
///
/// See [`Cors::allow_headers`] for more details.
///
/// [mdn]: https://developer.mozilla.org/en-US/docs/Web/HTTP/Headers/Access-Control-Allow-Headers
/// [`Cors::allow_headers`]: super::Cors::allow_headers
#[derive(Clone, Default, Debug)]
#[must_use]
pub struct AllowHeaders(HeaderValueInner);

impl AllowHeaders {
    /// Allow any headers by sending a wildcard (`*`)
    ///
    /// See [`Cors::allow_headers`] for more details.
    ///
    /// [`Cors::allow_headers`]: super::Cors::allow_headers
    pub fn any() -> Self {
        Self(HeaderValueInner::Exact(WILDCARD.clone()))
    }

    /// Set a single allowed header name without panicking on invalid input.
    pub fn try_exact<T>(header: T) -> Result<Self, CorsError>
    where
        T: TryInto<HeaderName>,
        T::Error: Into<CorsError>,
    {
        let name = header.try_into().map_err(Into::into)?;
        Ok(Self(HeaderValueInner::Exact(HeaderValue::from(name))))
    }

    /// Set multiple allowed headers
    ///
    /// See [`Cors::allow_headers`] for more details.
    ///
    /// [`Cors::allow_headers`]: super::Cors::allow_headers
    pub fn list<I>(headers: I) -> Self
    where
        I: IntoIterator<Item = HeaderName>,
    {
        let headers = headers.into_iter().map(Into::into);
        match separated_by_commas(headers) {
            None => Self(HeaderValueInner::None),
            Some(v) => Self(HeaderValueInner::Exact(v)),
        }
    }

    /// Fallibly set multiple allowed headers without panicking on invalid header names.
    pub fn try_list<I, T>(headers: I) -> Result<Self, CorsError>
    where
        I: IntoIterator<Item = T>,
        T: TryInto<HeaderName>,
        T::Error: Into<CorsError>,
    {
        let names = headers
            .into_iter()
            .map(|h| h.try_into().map_err(Into::into))
            .collect::<Result<Vec<_>, CorsError>>()?;
        Ok(Self::list(names))
    }

    /// Set allow headers by a closure
    ///
    /// See [`Cors::allow_headers`] for more details.
    ///
    /// [`Cors::allow_headers`]: super::Cors::allow_headers
    pub fn dynamic<C>(c: C) -> Self
    where
        C: Fn(Option<&HeaderValue>, &Request, &Depot) -> Option<HeaderValue>
            + Send
            + Sync
            + 'static,
    {
        Self(HeaderValueInner::Dynamic(Arc::new(c)))
    }

    /// Set allowed headers by an async closure.
    ///
    /// See [`Cors::allow_headers`] for more details.
    ///
    /// [`Cors::allow_headers`]: super::Cors::allow_headers
    pub fn dynamic_async<C, Fut>(c: C) -> Self
    where
        C: Fn(Option<&HeaderValue>, &Request, &Depot) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<HeaderValue>> + Send + 'static,
    {
        Self(HeaderValueInner::DynamicAsync(Arc::new(
            move |header, req, depot| Box::pin(c(header, req, depot)),
        )))
    }

    /// Allow any headers, by mirroring the preflight [`Access-Control-Request-Headers`][mdn]
    /// header.
    ///
    /// See [`Cors::allow_headers`] for more details.
    ///
    /// [`Cors::allow_headers`]: super::Cors::allow_headers
    ///
    /// [mdn]: https://developer.mozilla.org/en-US/docs/Web/HTTP/Headers/Access-Control-Request-Headers
    pub fn mirror_request() -> Self {
        Self(HeaderValueInner::MirrorRequest(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
        ))
    }

    pub(super) fn is_wildcard(&self) -> bool {
        matches!(&self.0, HeaderValueInner::Exact(v) if v == WILDCARD)
    }

    pub(super) async fn to_header(
        &self,
        origin: Option<&HeaderValue>,
        req: &Request,
        depot: &Depot,
    ) -> Option<(HeaderName, HeaderValue)> {
        let value = self.0.resolve(origin, req, depot).await?;
        Some((header::ACCESS_CONTROL_ALLOW_HEADERS, value))
    }
}

impl From<Any> for AllowHeaders {
    fn from(_: Any) -> Self {
        Self::any()
    }
}

impl<const N: usize> From<[HeaderName; N]> for AllowHeaders {
    fn from(arr: [HeaderName; N]) -> Self {
        Self::list(arr)
    }
}

impl From<Vec<HeaderName>> for AllowHeaders {
    fn from(vec: Vec<HeaderName>) -> Self {
        Self::list(vec)
    }
}

impl From<&str> for AllowHeaders {
    fn from(val: &str) -> Self {
        Self::list([HeaderName::from_str(val).expect("Invalid header name.")])
    }
}

impl From<&String> for AllowHeaders {
    fn from(val: &String) -> Self {
        Self::list([HeaderName::from_str(val).expect("Invalid header name.")])
    }
}

impl From<Vec<&str>> for AllowHeaders {
    fn from(vals: Vec<&str>) -> Self {
        Self::list(
            vals.into_iter()
                .map(|v| HeaderName::from_str(v).expect("Invalid header name."))
                .collect::<Vec<_>>(),
        )
    }
}
impl From<&Vec<String>> for AllowHeaders {
    fn from(vals: &Vec<String>) -> Self {
        Self::list(
            vals.iter()
                .map(|v| HeaderName::from_str(v).expect("Invalid header name."))
                .collect::<Vec<_>>(),
        )
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::header::{self, HeaderValue};
    use salvo_core::{Depot, Request};

    use super::super::inner::HeaderValueInner;
    use super::{AllowHeaders, Any, CorsError};

    #[test]
    fn try_exact_and_try_list_validate_header_names() {
        use std::error::Error as StdError;

        let exact = AllowHeaders::try_exact("x-custom-header").unwrap();
        assert!(matches!(exact.0, HeaderValueInner::Exact(ref v) if v == "x-custom-header"));

        let list = AllowHeaders::try_list(["content-type", "authorization"]).unwrap();
        assert!(
            matches!(list.0, HeaderValueInner::Exact(ref v) if v == "content-type,authorization")
        );

        let bad_exact = AllowHeaders::try_exact("bad header\nname").unwrap_err();
        assert!(matches!(bad_exact, CorsError::InvalidHeaderName(_)));
        assert!(StdError::source(&bad_exact).is_some());

        let bad_list = AllowHeaders::try_list(["content-type", "invalid header"]).unwrap_err();
        assert!(matches!(bad_list, CorsError::InvalidHeaderName(_)));
    }

    #[test]
    fn test_from_any() {
        let headers: AllowHeaders = Any.into();
        assert!(matches!(headers.0, HeaderValueInner::Exact(ref v) if v == "*"));
    }

    #[test]
    fn test_from_list() {
        let headers: AllowHeaders = vec![header::CONTENT_TYPE, header::ACCEPT].into();
        assert!(matches!(headers.0, HeaderValueInner::Exact(ref v) if v == "content-type,accept"));
    }

    #[tokio::test]
    async fn exact_and_dynamic_do_not_require_request_headers() {
        let req = Request::default();
        let depot = Depot::new();
        let origin = HeaderValue::from_static("https://example.com");

        let headers: AllowHeaders = vec![header::CONTENT_TYPE].into();
        let header = headers.to_header(Some(&origin), &req, &depot).await;
        assert_eq!(
            header,
            Some((
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("content-type")
            ))
        );

        let headers = AllowHeaders::dynamic(|_, _, _| Some(HeaderValue::from_static("x-dynamic")));
        let header = headers.to_header(Some(&origin), &req, &depot).await;
        assert_eq!(
            header,
            Some((
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("x-dynamic")
            ))
        );
    }
}
