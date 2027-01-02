use std::fmt::Debug;
use std::sync::Arc;

use salvo_core::http::header::{self, HeaderName, HeaderValue};
use salvo_core::{Depot, Request};

use super::{Any, CorsError, WILDCARD};
use crate::inner::HeaderValueListInner;

/// Holds configuration for how to set the [`Access-Control-Allow-Origin`][mdn] header.
///
/// See [`Cors::allow_origin`] for more details.
///
/// [mdn]: https://developer.mozilla.org/en-US/docs/Web/HTTP/Headers/Access-Control-Allow-Origin
/// [`Cors::allow_origin`]: super::Cors::allow_origin
#[derive(Clone, Default, Debug)]
#[must_use]
pub struct AllowOrigin(HeaderValueListInner);

impl AllowOrigin {
    /// Allow any origin by sending a wildcard (`*`)
    ///
    /// See [`Cors::allow_origin`] for more details.
    ///
    /// [`Cors::allow_origin`]: super::Cors::allow_origin
    pub fn any() -> Self {
        Self(HeaderValueListInner::Exact(WILDCARD.clone()))
    }

    /// Set a single allowed origin
    ///
    /// See [`Cors::allow_origin`] for more details.
    ///
    /// [`Cors::allow_origin`]: super::Cors::allow_origin
    pub fn exact(origin: HeaderValue) -> Self {
        Self(HeaderValueListInner::Exact(origin))
    }

    /// Fallibly set a single allowed origin without panicking on invalid header values.
    pub fn try_exact<T>(origin: T) -> Result<Self, CorsError>
    where
        T: TryInto<HeaderValue>,
        T::Error: Into<CorsError>,
    {
        let origin = origin.try_into().map_err(Into::into)?;
        Ok(Self::exact(origin))
    }

    /// Set multiple allowed origins
    ///
    /// See [`Cors::allow_origin`] for more details.
    ///
    /// # Panics
    ///
    /// Panics if the iterator contains a wildcard (`*`).
    ///
    /// [`Cors::allow_origin`]: super::Cors::allow_origin
    pub fn list<I>(origins: I) -> Self
    where
        I: IntoIterator<Item = HeaderValue>,
    {
        Self::try_list(origins).unwrap_or_else(|err| match err {
            CorsError::WildcardOriginInList => panic!(
                "Wildcard origin (`*`) cannot be passed to `AllowOrigin::list`. Use `AllowOrigin::any()` instead"
            ),
            other => panic!("{other}"),
        })
    }

    /// Fallibly set multiple allowed origins without panicking on invalid header values
    /// or wildcard (`*`) entries.
    pub fn try_list<I, T>(origins: I) -> Result<Self, CorsError>
    where
        I: IntoIterator<Item = T>,
        T: TryInto<HeaderValue>,
        T::Error: Into<CorsError>,
    {
        let origins = origins
            .into_iter()
            .map(|origin| origin.try_into().map_err(Into::into))
            .collect::<Result<Vec<_>, CorsError>>()?;
        if origins.contains(&WILDCARD) {
            Err(CorsError::WildcardOriginInList)
        } else {
            Ok(Self(HeaderValueListInner::List(origins)))
        }
    }

    /// Set the allowed origins by a closure
    ///
    /// See [`Cors::allow_origin`] for more details.
    ///
    /// [`Cors::allow_origin`]: super::Cors::allow_origin
    pub fn dynamic<C>(c: C) -> Self
    where
        C: Fn(Option<&HeaderValue>, &Request, &Depot) -> Option<HeaderValue>
            + Send
            + Sync
            + 'static,
    {
        Self(HeaderValueListInner::Dynamic(Arc::new(c)))
    }

    /// Set the allowed origins by an async closure.
    ///
    /// See [`Cors::allow_origin`] for more details.
    ///
    /// [`Cors::allow_origin`]: super::Cors::allow_origin
    pub fn dynamic_async<C, Fut>(c: C) -> Self
    where
        C: Fn(Option<&HeaderValue>, &Request, &Depot) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<HeaderValue>> + Send + 'static,
    {
        Self(HeaderValueListInner::DynamicAsync(Arc::new(
            move |header, req, depot| Box::pin(c(header, req, depot)),
        )))
    }

    /// Allow any non-`null` origin by mirroring the request `Origin` header.
    ///
    /// Requests with `Origin: null` (for example from sandboxed `<iframe>`s, `data:` URLs, or
    /// `file:` documents) are not reflected, because reflecting `null` alongside
    /// `Access-Control-Allow-Credentials: true` allows any origin to bypass CORS checks via a
    /// sandboxed iframe. If you explicitly need to reflect `Origin: null`, use
    /// [`Self::mirror_request_including_null`].
    ///
    /// See [`Cors::allow_origin`] for more details.
    ///
    /// [`Cors::allow_origin`]: super::Cors::allow_origin
    pub fn mirror_request() -> Self {
        Self::dynamic(|v, _, _| {
            v.filter(|origin| !origin.as_bytes().trim_ascii().eq_ignore_ascii_case(b"null"))
                .cloned()
        })
    }

    /// Allow any origin — **including `Origin: null`** — by mirroring the request `Origin` header.
    ///
    /// # Security Warning
    ///
    /// Reflecting `Origin: null` is dangerous, especially when combined with
    /// `allow_credentials(true)`: any third-party website can create an
    /// `<iframe sandbox="allow-scripts">` whose requests carry `Origin: null`, allowing it to
    /// make credentialed cross-origin requests and read sensitive responses. Prefer
    /// [`Self::mirror_request`] unless you specifically need to support `null` origins on
    /// unauthenticated endpoints.
    ///
    /// See [`Cors::allow_origin`] for more details.
    ///
    /// [`Cors::allow_origin`]: super::Cors::allow_origin
    pub fn mirror_request_including_null() -> Self {
        Self::dynamic(|v, _, _| v.cloned())
    }

    pub(super) fn is_wildcard(&self) -> bool {
        matches!(&self.0, HeaderValueListInner::Exact(v) if v == WILDCARD)
    }

    pub(super) fn has_null_origin(&self) -> bool {
        let is_null = |v: &HeaderValue| v.as_bytes().trim_ascii().eq_ignore_ascii_case(b"null");
        match &self.0 {
            HeaderValueListInner::Exact(v) => is_null(v),
            HeaderValueListInner::List(list) => list.iter().any(is_null),
            HeaderValueListInner::Dynamic(_) | HeaderValueListInner::DynamicAsync(_) => false,
        }
    }

    pub(super) async fn to_header(
        &self,
        origin: Option<&HeaderValue>,
        req: &Request,
        depot: &Depot,
    ) -> Option<(HeaderName, HeaderValue)> {
        let allow_origin = match &self.0 {
            HeaderValueListInner::Exact(v) => v.clone(),
            HeaderValueListInner::List(l) => origin.filter(|o| l.contains(o))?.clone(),
            HeaderValueListInner::Dynamic(c) => c(origin, req, depot)?,
            HeaderValueListInner::DynamicAsync(c) => c(origin, req, depot).await?,
        };

        Some((header::ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin))
    }
}

impl From<Any> for AllowOrigin {
    fn from(_: Any) -> Self {
        Self::any()
    }
}

impl From<HeaderValue> for AllowOrigin {
    fn from(val: HeaderValue) -> Self {
        Self::exact(val)
    }
}

impl<const N: usize> From<[HeaderValue; N]> for AllowOrigin {
    fn from(arr: [HeaderValue; N]) -> Self {
        Self::list(arr)
    }
}

impl From<Vec<HeaderValue>> for AllowOrigin {
    fn from(vec: Vec<HeaderValue>) -> Self {
        Self::list(vec)
    }
}

impl From<&str> for AllowOrigin {
    fn from(val: &str) -> Self {
        Self::exact(HeaderValue::from_str(val).expect("invalid `HeaderValue`"))
    }
}

impl From<&String> for AllowOrigin {
    fn from(val: &String) -> Self {
        Self::exact(HeaderValue::from_str(val).expect("invalid `HeaderValue`"))
    }
}

impl From<Vec<&str>> for AllowOrigin {
    fn from(vals: Vec<&str>) -> Self {
        Self::list(
            vals.iter()
                .map(|v| HeaderValue::from_str(v).expect("invalid `HeaderValue`"))
                .collect::<Vec<_>>(),
        )
    }
}
impl<const N: usize> From<[&str; N]> for AllowOrigin {
    fn from(vals: [&str; N]) -> Self {
        Self::list(
            vals.iter()
                .map(|v| HeaderValue::from_str(v).expect("invalid `HeaderValue`"))
                .collect::<Vec<_>>(),
        )
    }
}
impl From<&Vec<String>> for AllowOrigin {
    fn from(vals: &Vec<String>) -> Self {
        Self::list(
            vals.iter()
                .map(|v| HeaderValue::from_str(v).expect("invalid `HeaderValue`"))
                .collect::<Vec<_>>(),
        )
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::header::HeaderValue;

    use super::{AllowOrigin, Any, CorsError, HeaderValueListInner, WILDCARD};

    #[test]
    fn test_from_any() {
        let origin: AllowOrigin = Any.into();
        assert!(matches!(origin.0, HeaderValueListInner::Exact(ref v) if v == "*"));
    }

    #[test]
    fn test_from_list() {
        let origin: AllowOrigin = vec!["https://example.com"].into();
        assert!(
            matches!(origin.0, HeaderValueListInner::List(ref v) if v == &vec![HeaderValue::from_static("https://example.com")])
        );
    }

    #[test]
    #[should_panic]
    fn test_list_with_wildcard() {
        let _: AllowOrigin = vec![WILDCARD.clone()].into();
    }

    #[test]
    fn try_exact_and_try_list_reject_invalid_values_and_wildcards() {
        use std::error::Error as StdError;

        assert!(AllowOrigin::try_exact("https://example.com").is_ok());
        let bad_val = AllowOrigin::try_exact("https://bad\r\norigin.example").unwrap_err();
        assert!(matches!(bad_val, CorsError::InvalidHeaderValue(_)));
        assert!(StdError::source(&bad_val).is_some());

        assert!(AllowOrigin::try_list(["https://a.example", "https://b.example"]).is_ok());
        assert!(matches!(
            AllowOrigin::try_list(["https://a.example", "*"]).unwrap_err(),
            CorsError::WildcardOriginInList
        ));
        assert!(matches!(
            AllowOrigin::try_list([WILDCARD.clone()]).unwrap_err(),
            CorsError::WildcardOriginInList
        ));
        assert!(matches!(
            AllowOrigin::try_list(["https://bad\norigin.example"]).unwrap_err(),
            CorsError::InvalidHeaderValue(_)
        ));
    }

    #[tokio::test]
    async fn mirror_request_rejects_null_origin_by_default() {
        use salvo_core::http::header::ACCESS_CONTROL_ALLOW_ORIGIN;
        use salvo_core::{Depot, Request};

        let mirror = AllowOrigin::mirror_request();
        let req = Request::new();
        let depot = Depot::new();

        let normal = HeaderValue::from_static("https://app.example.com");
        assert_eq!(
            mirror.to_header(Some(&normal), &req, &depot).await,
            Some((ACCESS_CONTROL_ALLOW_ORIGIN, normal.clone()))
        );

        for null_val in ["null", "NULL", "Null", " null "] {
            let null_header = HeaderValue::from_static(null_val);
            assert!(
                mirror
                    .to_header(Some(&null_header), &req, &depot)
                    .await
                    .is_none(),
                "mirror_request() must not reflect Origin: {null_val:?}"
            );
        }

        let mirror_with_null = AllowOrigin::mirror_request_including_null();
        let null_header = HeaderValue::from_static("null");
        assert_eq!(
            mirror_with_null
                .to_header(Some(&null_header), &req, &depot)
                .await,
            Some((ACCESS_CONTROL_ALLOW_ORIGIN, null_header))
        );
    }
}
