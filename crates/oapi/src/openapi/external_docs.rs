//! Implements [OpenAPI External Docs Object][external_docs] types.
//!
//! [external_docs]: https://spec.openapis.org/oas/latest.html#external-documentation-object
use serde::{Deserialize, Serialize};

use crate::PropMap;

/// Reference of external resource allowing extended documentation.
#[non_exhaustive]
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExternalDocs {
    /// Target URL for the external documentation location.
    pub url: String,
    /// Additional description supporting markdown syntax of the external documentation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Optional extensions "x-something"
    #[serde(
        skip_serializing_if = "PropMap::is_empty",
        serialize_with = "crate::openapi::map::serialize_json_map",
        flatten
    )]
    pub extensions: PropMap<String, serde_json::Value>,
}

impl ExternalDocs {
    /// Construct a new [`ExternalDocs`].
    ///
    /// Function takes target url argument for the external documentation location.
    ///
    /// # Examples
    ///
    /// ```
    /// # use salvo_oapi::ExternalDocs;
    /// let external_docs = ExternalDocs::new("https://pet-api.external.docs");
    /// ```
    #[must_use]
    pub fn new<S: AsRef<str>>(url: S) -> Self {
        Self {
            url: url.as_ref().to_owned(),
            ..Default::default()
        }
    }

    /// Add target url for external documentation location.
    #[must_use]
    pub fn url<I: Into<String>>(mut self, url: I) -> Self {
        self.url = url.into();
        self
    }

    /// Add additional description of external documentation.
    #[must_use]
    pub fn description<S: Into<String>>(mut self, description: S) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Add openapi extensions (`x-something`) for [`ExternalDocs`].
    #[must_use]
    pub fn extensions(mut self, extensions: PropMap<String, serde_json::Value>) -> Self {
        self.extensions = extensions;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_external_docs() {
        let external_docs = ExternalDocs::default();
        assert_eq!(external_docs.url, "");
        assert_eq!(external_docs.description, None);
    }

    #[test]
    fn test_build_external_docs() {
        let external_docs = ExternalDocs::default();
        let external_docs_with_url = external_docs
            .url("https://pet-api.external.docs")
            .description("description");

        assert_eq!(external_docs_with_url.url, "https://pet-api.external.docs");
        assert_eq!(
            external_docs_with_url.description,
            Some("description".to_owned())
        );
    }
}
