use std::fmt::{self, Debug, Display, Formatter};
use std::ops::{Deref, DerefMut};

use serde::{Deserialize, Deserializer};

use crate::Depot;
use crate::extract::{Extractible, Metadata};
use crate::http::{ParseError, Request};

/// Extracts a parameter from a request header.
///
/// Sequence types use comma-separated elements, combining repeated header lines
/// in their original order. Scalar strings retain commas. This matches the
/// default OpenAPI `Simple` encoding for header parameters.
pub struct HeaderParam<T, const REQUIRED: bool = true>(Option<T>);
impl<T> HeaderParam<T, true> {
    /// Consumes self and returns the value of the parameter.
    pub fn into_inner(self) -> T {
        self.0
            .expect("`HeaderParam<T, true>` into_inner get `None`")
    }
}
impl<T> HeaderParam<T, false> {
    /// Consumes self and returns the value of the parameter.
    pub fn into_inner(self) -> Option<T> {
        self.0
    }
}

impl<T> Deref for HeaderParam<T, true> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.0
            .as_ref()
            .expect("`HeaderParam<T, true>` deref returned `None`")
    }
}
impl<T> Deref for HeaderParam<T, false> {
    type Target = Option<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for HeaderParam<T, true> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
            .as_mut()
            .expect("`HeaderParam<T, true>` deref_mut returned `None`")
    }
}
impl<T> DerefMut for HeaderParam<T, false> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<'de, T, const R: bool> Deserialize<'de> for HeaderParam<T, R>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        T::deserialize(deserializer).map(|value| Self(Some(value)))
    }
}
// impl<'de, T> Deserialize<'de> for HeaderParam<T, false>
// where
//     T: Deserialize<'de>,
// {
//     fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
//     where
//         D: Deserializer<'de>,
//     {
//         T::deserialize(deserializer).map(|value| Self(Some(value)))
//     }
// }

impl<T, const R: bool> fmt::Debug for HeaderParam<T, R>
where
    T: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl<T: Display> Display for HeaderParam<T, true> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0
            .as_ref()
            .expect("HeaderParam value should not be None")
            .fmt(f)
    }
}

// Distinguish a missing field from a present field that deserializes to an
// empty collection. Inspect and deserialize the same header lookup.
fn header_value<'de, T: Deserialize<'de>>(
    req: &'de Request,
    name: &str,
) -> Option<Result<T, crate::serde::ValError>> {
    let mut values = req.headers().get_all(name).iter();
    let first = values.next()?;
    let text = std::iter::once(first)
        .chain(values)
        .filter_map(|value| value.to_str().ok());
    Some(crate::serde::from_header_multi_val_with_key(name, text))
}

impl<'ex, T> Extractible<'ex> for HeaderParam<T, true>
where
    T: Deserialize<'ex>,
{
    fn metadata() -> &'static Metadata {
        static METADATA: Metadata = Metadata::new("");
        &METADATA
    }
    #[allow(refining_impl_trait)]
    async fn extract(_req: &'ex mut Request, _depot: &'ex mut Depot) -> Result<Self, ParseError> {
        Err(ParseError::other(
            "header parameter cannot be extracted without a parameter name",
        ))
    }
    #[allow(refining_impl_trait)]
    async fn extract_with_arg(
        req: &'ex mut Request,
        _depot: &'ex mut Depot,
        arg: &str,
    ) -> Result<Self, ParseError> {
        let value = header_value::<T>(req, arg)
            .ok_or_else(|| ParseError::other(format!("header parameter {arg} not found")))?;
        let value = value.map_err(|_| {
            ParseError::other(format!(
                "header parameter {arg} not found or convert to type failed"
            ))
        })?;
        Ok(Self(Some(value)))
    }
}

impl<'ex, T> Extractible<'ex> for HeaderParam<T, false>
where
    T: Deserialize<'ex>,
{
    fn metadata() -> &'static Metadata {
        static METADATA: Metadata = Metadata::new("");
        &METADATA
    }
    #[allow(refining_impl_trait)]
    async fn extract(_req: &'ex mut Request, _depot: &'ex mut Depot) -> Result<Self, ParseError> {
        Err(ParseError::other(
            "header parameter cannot be extracted without a parameter name",
        ))
    }
    #[allow(refining_impl_trait)]
    async fn extract_with_arg(
        req: &'ex mut Request,
        _depot: &'ex mut Depot,
        arg: &str,
    ) -> Result<Self, ParseError> {
        Ok(Self(header_value(req, arg).and_then(Result::ok)))
    }
}

#[cfg(test)]
mod tests {
    use http::header::HeaderValue;

    use super::*;
    use crate::test::TestClient;

    #[test]
    fn test_required_header_param_into_inner() {
        let param = HeaderParam::<String, true>(Some("param".to_owned()));
        assert_eq!("param".to_owned(), param.into_inner());
    }

    #[test]
    fn test_required_header_param_deref() {
        let param = HeaderParam::<String, true>(Some("param".to_owned()));
        assert_eq!(&"param".to_owned(), param.deref())
    }

    #[test]
    fn test_required_header_param_deref_mut() {
        let mut param = HeaderParam::<String, true>(Some("param".to_owned()));
        assert_eq!(&mut "param".to_owned(), param.deref_mut())
    }

    #[test]
    fn test_header_param_into_inner() {
        let param = HeaderParam::<String, false>(Some("param".to_owned()));
        assert_eq!(Some("param".to_owned()), param.into_inner());
    }

    #[test]
    fn test_header_param_deref() {
        let param = HeaderParam::<String, false>(Some("param".to_owned()));
        assert_eq!(&Some("param".to_owned()), param.deref())
    }

    #[test]
    fn test_header_param_deref_mut() {
        let mut param = HeaderParam::<String, false>(Some("param".to_owned()));
        assert_eq!(&mut Some("param".to_owned()), param.deref_mut())
    }

    #[test]
    fn test_header_param_deserialize() {
        let param = serde_json::from_str::<HeaderParam<String, true>>(r#""param""#).unwrap();
        assert_eq!(param.0.unwrap(), "param");
    }

    #[test]
    fn test_header_param_debug() {
        let param = HeaderParam::<String, true>(Some("param".to_owned()));
        assert_eq!(format!("{param:?}"), r#"Some("param")"#);
    }

    #[test]
    fn test_header_param_display() {
        let param = HeaderParam::<String, true>(Some("param".to_owned()));
        assert_eq!(format!("{param}"), "param");
    }

    #[test]
    fn test_required_header_param_metadata() {
        let metadata = HeaderParam::<String, true>::metadata();
        assert_eq!("", metadata.name);
    }

    #[tokio::test]
    async fn test_required_header_param_extract() {
        let mut req = Request::new();
        let mut depot = Depot::new();
        assert!(
            HeaderParam::<String, true>::extract(&mut req, &mut depot)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_required_header_param_extract_with_value() {
        let mut req = TestClient::get("http://127.0.0.1:5801").build_hyper();
        req.headers_mut()
            .append("param", HeaderValue::from_static("param"));
        let schema = req.uri().scheme().cloned().unwrap();
        let mut req = Request::from_hyper(req, schema);
        let mut depot = Depot::new();
        let result =
            HeaderParam::<String, true>::extract_with_arg(&mut req, &mut depot, "param").await;
        assert_eq!(result.unwrap().0.unwrap(), "param");
    }

    #[tokio::test]
    async fn test_required_header_param_extract_missing_value_returns_error() {
        let req = TestClient::get("http://127.0.0.1:5801").build_hyper();
        let schema = req.uri().scheme().cloned().unwrap();
        let mut req = Request::from_hyper(req, schema);
        let mut depot = Depot::new();
        let result =
            HeaderParam::<String, true>::extract_with_arg(&mut req, &mut depot, "param").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn repeated_header_values_are_distinct_from_a_missing_collection() {
        let mut req = Request::new();
        let mut depot = Depot::new();
        let missing =
            HeaderParam::<Vec<String>, false>::extract_with_arg(&mut req, &mut depot, "x-label")
                .await
                .unwrap();
        assert!(missing.0.is_none());
        for value in ["one", "two"] {
            req.headers_mut()
                .append("x-label", HeaderValue::from_static(value));
        }
        let labels = HeaderParam::<Vec<&str>>::extract_with_arg(&mut req, &mut depot, "x-label")
            .await
            .unwrap();
        assert_eq!(labels.into_inner(), ["one", "two"]);
    }

    #[test]
    fn test_header_param_metadata() {
        let metadata = HeaderParam::<String, false>::metadata();
        assert_eq!("", metadata.name);
    }

    #[tokio::test]
    async fn test_header_param_extract() {
        let mut req = Request::new();
        let mut depot = Depot::new();
        assert!(
            HeaderParam::<String, false>::extract(&mut req, &mut depot)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_header_param_extract_with_value() {
        let mut req = TestClient::get("http://127.0.0.1:5801").build_hyper();
        req.headers_mut()
            .append("param", HeaderValue::from_static("param"));
        let schema = req.uri().scheme().cloned().unwrap();
        let mut req = Request::from_hyper(req, schema);
        let mut depot = Depot::new();
        let result =
            HeaderParam::<String, false>::extract_with_arg(&mut req, &mut depot, "param").await;
        assert_eq!(result.unwrap().0.unwrap(), "param");
    }

    #[tokio::test]
    #[should_panic]
    async fn test_header_param_extract_with_value_panic() {
        let req = TestClient::get("http://127.0.0.1:5801").build_hyper();
        let schema = req.uri().scheme().cloned().unwrap();
        let mut req = Request::from_hyper(req, schema);
        let mut depot = Depot::new();
        let result =
            HeaderParam::<String, false>::extract_with_arg(&mut req, &mut depot, "param").await;
        assert_eq!(result.unwrap().0.unwrap(), "param");
    }
}
