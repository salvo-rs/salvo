use std::collections::HashMap;

use salvo_core::{Request, async_trait};
use serde_json::Value;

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
#[async_trait]
impl CsrfTokenFinder for JsonFinder {
    async fn find_token(&self, req: &mut Request) -> Option<String> {
        let data = req.parse_json::<HashMap<String, Value>>().await;
        if let Ok(data) = data
            && let Some(value) = data.get(&self.field_name)
            && let Some(token) = value.as_str()
        {
            Some(token.to_owned())
        } else {
            None
        }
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
}
