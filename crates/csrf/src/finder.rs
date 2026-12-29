use std::borrow::Cow;
use std::fmt;

use salvo_core::http::Mime;
use salvo_core::{Request, async_trait};
use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor,
};

/// Used to find csrf token from request.
#[async_trait]
pub trait CsrfTokenFinder: Send + Sync + 'static {
    /// Find token from request.
    async fn find_token(&self, req: &mut Request) -> Option<String>;
}

/// Find token from http request header.
#[derive(Clone, Debug)]
pub struct HeaderFinder {
    header_name: String,
}
impl HeaderFinder {
    /// Creates a new `HeaderFinder`; you can use a value like `x-csrf-token`.
    #[inline]
    pub fn new(header_name: impl Into<String>) -> Self {
        Self {
            header_name: header_name.into(),
        }
    }
}
#[async_trait]
impl CsrfTokenFinder for HeaderFinder {
    #[inline]
    async fn find_token(&self, req: &mut Request) -> Option<String> {
        req.header(&self.header_name)
    }
}

/// Find a token in URL-encoded forms. For file uploads, prefer a header or opt in with
/// [`Self::allow_multipart`].
#[derive(Clone, Debug)]
pub struct FormFinder {
    allow_multipart: bool,
    field_name: String,
}
impl FormFinder {
    /// Creates a new `FormFinder`.
    #[inline]
    pub fn new(field_name: impl Into<String>) -> Self {
        Self {
            allow_multipart: false,
            field_name: field_name.into(),
        }
    }

    /// Allow multipart parsing, including temporary file creation, before
    /// token verification. Apply appropriate upload limits before enabling it.
    #[must_use]
    pub fn allow_multipart(mut self, allow: bool) -> Self {
        self.allow_multipart = allow;
        self
    }
}
#[async_trait]
impl CsrfTokenFinder for FormFinder {
    #[inline]
    async fn find_token(&self, req: &mut Request) -> Option<String> {
        if !self.allow_multipart
            && req
                .content_type()
                .is_some_and(|mime| mime.type_().as_str() == "multipart")
        {
            return None;
        }
        req.form(&self.field_name).await
    }
}

/// Find token from request json body.
#[derive(Clone, Debug)]
pub struct JsonFinder {
    field_name: String,
}
impl JsonFinder {
    /// Creates a new `JsonFinder`.
    #[inline]
    pub fn new(field_name: impl Into<String>) -> Self {
        Self {
            field_name: field_name.into(),
        }
    }
}
fn is_json_content_type(ctype: &Mime) -> bool {
    let subtype = ctype.subtype();
    (ctype.type_() == "application" && subtype == "json")
        || ctype.suffix().is_some_and(|suffix| suffix == "json")
        || subtype.as_str().ends_with("+json")
}

struct OptionalStringValue(Option<String>);

impl<'de> Deserialize<'de> for OptionalStringValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StringOrSkipVisitor;

        impl<'de> Visitor<'de> for StringOrSkipVisitor {
            type Value = OptionalStringValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(OptionalStringValue(Some(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(OptionalStringValue(Some(value)))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptionalStringValue(None))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptionalStringValue(None))
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptionalStringValue(None))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptionalStringValue(None))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OptionalStringValue(None))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OptionalStringValue(None))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptionalStringValue(None))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptionalStringValue(None))
            }
        }

        deserializer.deserialize_any(StringOrSkipVisitor)
    }
}

struct TopLevelTokenSeed<'a> {
    field_name: &'a str,
}

impl<'de> DeserializeSeed<'de> for TopLevelTokenSeed<'_> {
    type Value = Option<String>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TopLevelMapVisitor<'a> {
            field_name: &'a str,
        }

        impl<'de> Visitor<'de> for TopLevelMapVisitor<'_> {
            type Value = Option<String>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut found = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key == self.field_name {
                        let OptionalStringValue(value) = map.next_value()?;
                        found = value;
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(found)
            }
        }

        deserializer.deserialize_map(TopLevelMapVisitor {
            field_name: self.field_name,
        })
    }
}

#[async_trait]
impl CsrfTokenFinder for JsonFinder {
    async fn find_token(&self, req: &mut Request) -> Option<String> {
        let ctype = req.content_type()?;
        if !is_json_content_type(&ctype) {
            return None;
        }
        let payload = req.payload().await.ok()?;
        if payload.is_empty() {
            return None;
        }
        let mut de = serde_json::Deserializer::from_slice(payload);
        let token = TopLevelTokenSeed {
            field_name: &self.field_name,
        }
        .deserialize(&mut de)
        .ok()?;
        de.end().ok()?;
        token
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::test::TestClient;

    use super::*;

    #[tokio::test]
    async fn test_header_finder() {
        let header_finder = HeaderFinder::new("x-csrf-token");
        let mut req = TestClient::get("http://test.com")
            .add_header("x-csrf-token", "test_token", true)
            .build();
        let token = header_finder.find_token(&mut req).await;
        assert_eq!(token, Some("test_token".to_owned()));
    }

    #[tokio::test]
    async fn multipart_token_parsing_is_opt_in_and_preserves_the_body() {
        let mut req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=B", true)
            .body("--B\r\nContent-Disposition: form-data; name=\"token\"\r\n\r\nvalue\r\n--B--\r\n")
            .build();
        let finder = FormFinder::new("token");
        assert!(finder.find_token(&mut req).await.is_none());
        assert_eq!(
            finder
                .allow_multipart(true)
                .find_token(&mut req)
                .await
                .as_deref(),
            Some("value")
        );
    }

    #[tokio::test]
    async fn test_form_finder() {
        let form_finder = FormFinder::new("csrf-token");
        let mut req = TestClient::get("http://test.com")
            .raw_form("csrf-token=test_token")
            .build();
        let token = form_finder.find_token(&mut req).await;
        assert_eq!(token, Some("test_token".to_owned()));
    }

    #[tokio::test]
    async fn test_json_finder() {
        let json_finder = JsonFinder::new("csrf-token");
        let mut req = TestClient::get("http://test.com")
            .raw_json(r#"{"csrf-token":"test_token"}"#)
            .build();
        let token = json_finder.find_token(&mut req).await;
        assert_eq!(token, Some("test_token".to_owned()));
    }

    #[tokio::test]
    async fn test_json_finder_not_string() {
        let json_finder = JsonFinder::new("csrf-token");
        let mut req = TestClient::get("http://test.com")
            .raw_json(r#"{"csrf-token":123}"#)
            .build();
        let token = json_finder.find_token(&mut req).await;
        assert_eq!(token, None);
    }

    #[tokio::test]
    async fn test_json_finder_checks_content_type_and_skips_unrelated_nested_fields() {
        let json_finder = JsonFinder::new("csrf-token");

        // Non-JSON content-type is skipped without parsing body as JSON.
        let mut non_json = TestClient::post("http://test.com")
            .add_header("content-type", "text/plain", true)
            .body(r#"{"csrf-token":"ignored"}"#)
            .build();
        assert_eq!(json_finder.find_token(&mut non_json).await, None);

        // Vendor +json media types and large nested unrelated fields stream cleanly.
        let mut plus_json = TestClient::post("http://test.com")
            .add_header("content-type", "application/vnd.api+json", true)
            .body(r#"{"nested":{"csrf-token":"wrong"},"items":[1,2,{"a":true}],"csrf-token":"right_token","after":[null]}"#)
            .build();
        assert_eq!(
            json_finder.find_token(&mut plus_json).await.as_deref(),
            Some("right_token")
        );
    }
}
