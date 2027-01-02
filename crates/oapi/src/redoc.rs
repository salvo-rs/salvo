//! This crate implements necessary boiler plate code to serve ReDoc via web server. It
//! works as a bridge for serving the OpenAPI documentation created with [`salvo`][salvo] library in the
//! ReDoc.
//!
//! [salvo]: <https://docs.rs/salvo/>
//!
use salvo_core::writing::Text;
use salvo_core::{async_trait, Depot, FlowCtrl, Handler, Request, Response, Router};
use std::borrow::Cow;

use crate::html::{
    description_meta, escape_html, json_string, keywords_meta, render_template, sanitize_ui_url,
    sri_attrs,
};

const INDEX_TMPL: &str = r#"
<!DOCTYPE html>
<html>
  <head>
    <title>{{title}}</title>
    {{keywords}}
    {{description}}
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <style>
      body {
        margin: 0;
        padding: 0;
      }
    </style>
  </head>

  <body>
    <div id="redoc-container"></div>
    <script src="{{lib_url}}"{{sri_attrs}}></script>
    <script>
      Redoc.init(
        {{spec_url}},
        {},
        document.getElementById("redoc-container")
      );
    </script>
  </body>
</html>
"#;

const DEFAULT_LIB_URL: &str = "https://cdn.redoc.ly/redoc/v2.1.5/bundles/redoc.standalone.js";
const DEFAULT_LIB_INTEGRITY: &str =
    "sha384-0GrsyTQc9Oqd8h+b2dbc4XdR2T/DYpy0tLNNstyx+LBMUyiBbcWPbEs9aRmUcaxD";

/// Implements [`Handler`] for serving ReDoc.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct ReDoc {
    /// The title of the html page. The default title is "ReDoc".
    pub title: Cow<'static, str>,
    /// The version of the html page.
    pub keywords: Option<Cow<'static, str>>,
    /// The description of the html page.
    pub description: Option<Cow<'static, str>>,
    /// The lib url path.
    pub lib_url: Cow<'static, str>,
    /// Optional Subresource Integrity hash (e.g. `"sha384-..."`) for `lib_url`.
    pub integrity: Option<Cow<'static, str>>,
    custom_integrity: bool,
    /// The spec url path.
    pub spec_url: Cow<'static, str>,
}

impl ReDoc {
    /// Create a new [`ReDoc`] for given path.
    ///
    /// Path argument will expose the ReDoc to the user and should be something that
    /// the underlying application framework / library supports.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use salvo_oapi::redoc::ReDoc;
    /// let doc = ReDoc::new("/openapi.json");
    /// ```
    #[must_use]
    pub fn new(spec_url: impl Into<Cow<'static, str>>) -> Self {
        Self {
            title: "ReDoc".into(),
            keywords: None,
            description: None,
            lib_url: DEFAULT_LIB_URL.into(),
            integrity: Some(DEFAULT_LIB_INTEGRITY.into()),
            custom_integrity: false,
            spec_url: spec_url.into(),
        }
    }

    /// Set title of the html page. The default title is "ReDoc".
    #[must_use]
    pub fn title(mut self, title: impl Into<Cow<'static, str>>) -> Self {
        self.title = title.into();
        self
    }

    /// Set keywords of the html page.
    #[must_use]
    pub fn keywords(mut self, keywords: impl Into<Cow<'static, str>>) -> Self {
        self.keywords = Some(keywords.into());
        self
    }

    /// Set description of the html page.
    #[must_use]
    pub fn description(mut self, description: impl Into<Cow<'static, str>>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the lib url path.
    ///
    /// Setting a custom `lib_url` clears the built-in default Subresource Integrity hash unless
    /// a custom hash was explicitly configured via [`Self::integrity`].
    #[must_use]
    pub fn lib_url(mut self, lib_url: impl Into<Cow<'static, str>>) -> Self {
        let lib_url = lib_url.into();
        if !self.custom_integrity {
            if lib_url == DEFAULT_LIB_URL && self.integrity.is_none() {
                self.integrity = Some(Cow::Borrowed(DEFAULT_LIB_INTEGRITY));
            } else if lib_url != DEFAULT_LIB_URL
                && self.integrity.as_deref() == Some(DEFAULT_LIB_INTEGRITY)
            {
                self.integrity = None;
            }
        }
        self.lib_url = lib_url;
        self
    }

    /// Set the Subresource Integrity (`integrity`) hash for the external `lib_url` script.
    ///
    /// Pair this with a version-pinned [`Self::lib_url`] so browsers verify the CDN bundle
    /// with `integrity="..." crossorigin="anonymous"`.
    #[must_use]
    pub fn integrity(mut self, integrity: impl Into<Cow<'static, str>>) -> Self {
        self.integrity = Some(integrity.into());
        self.custom_integrity = true;
        self
    }

    /// Disable Subresource Integrity (`integrity`) verification on the external `lib_url` script.
    #[must_use]
    pub fn without_integrity(mut self) -> Self {
        self.integrity = None;
        self.custom_integrity = true;
        self
    }

    /// Consumes the [`ReDoc`] and returns [`Router`] with the [`ReDoc`] as handler.
    pub fn into_router(self, path: impl Into<String>) -> Router {
        Router::with_path(path.into()).goal(self)
    }
}

#[async_trait]
impl Handler for ReDoc {
    async fn handle(&self, _req: &mut Request, _depot: &mut Depot, res: &mut Response, _ctrl: &mut FlowCtrl) {
        let keywords = self
            .keywords
            .as_ref()
            .map(|s| keywords_meta(s))
            .unwrap_or_default();
        let description = self
            .description
            .as_ref()
            .map(|s| description_meta(s))
            .unwrap_or_default();
        let sanitized_lib_url = sanitize_ui_url(&self.lib_url);
        let effective_integrity = self.integrity.as_deref().filter(|&hash| {
            sanitized_lib_url != "about:blank"
                && (self.custom_integrity
                    || hash != DEFAULT_LIB_INTEGRITY
                    || self.lib_url == DEFAULT_LIB_URL)
        });
        let sri = sri_attrs(effective_integrity);
        let title = escape_html(&self.title);
        let spec_url = json_string(sanitize_ui_url(&self.spec_url));
        let lib_url = escape_html(sanitized_lib_url);
        let html = render_template(
            INDEX_TMPL,
            &[
                ("{{title}}", &title),
                ("{{keywords}}", &keywords),
                ("{{description}}", &description),
                ("{{lib_url}}", &lib_url),
                ("{{sri_attrs}}", &sri),
                ("{{spec_url}}", &spec_url),
            ],
        );
        res.headers_mut().insert(
            salvo_core::http::header::X_CONTENT_TYPE_OPTIONS,
            salvo_core::http::HeaderValue::from_static("nosniff"),
        );
        res.render(Text::Html(html));
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::test::{ResponseExt, TestClient};

    use super::*;

    #[tokio::test]
    async fn redoc_pins_default_cdn_with_sri_and_clears_on_custom_url() {
        let default_html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(ReDoc::new("/openapi.json")))
            .await
            .take_string()
            .await
            .unwrap();
        assert!(default_html.contains(DEFAULT_LIB_URL));
        assert!(default_html.contains(DEFAULT_LIB_INTEGRITY));

        let custom_html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(ReDoc::new("/openapi.json").lib_url("/local/redoc.js")))
            .await
            .take_string()
            .await
            .unwrap();
        assert!(custom_html.contains(r#"<script src="/local/redoc.js"></script>"#));
        assert!(!custom_html.contains("integrity="));

        let mut field_sri = ReDoc::new("/openapi.json");
        field_sri.integrity = Some("sha384-field-redoc".into());
        let field_sri = field_sri.lib_url("/local/redoc.js");
        let field_html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(field_sri))
            .await
            .take_string()
            .await
            .unwrap();
        assert!(field_html.contains(
            r#"<script src="/local/redoc.js" integrity="sha384-field-redoc" crossorigin="anonymous"></script>"#
        ));
    }

    #[tokio::test]
    async fn redoc_renders_subresource_integrity_when_configured() {
        let doc = ReDoc::new("/openapi.json")
            .lib_url("https://cdn.redoc.ly/redoc/v2.1.5/bundles/redoc.standalone.js")
            .integrity("sha384-redocdigest");
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(doc))
            .await
            .take_string()
            .await
            .unwrap();

        assert!(html.contains(
            r#"<script src="https://cdn.redoc.ly/redoc/v2.1.5/bundles/redoc.standalone.js" integrity="sha384-redocdigest" crossorigin="anonymous"></script>"#
        ));
    }

    #[tokio::test]
    async fn redoc_prevents_placeholder_reexpansion_and_dangerous_url_schemes() {
        let doc = ReDoc::new("/openapi.json?x={{sri_attrs}}")
            .title("{{lib_url}}")
            .lib_url("https://cdn.redoc.ly/redoc/v2.1.5/bundles/redoc.standalone.js?m={{sri_attrs}}")
            .integrity("sha384-redocdigest");
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(doc))
            .await
            .take_string()
            .await
            .unwrap();

        assert!(html.contains("<title>{{lib_url}}</title>"));
        assert!(html.contains(r#""/openapi.json?x={{sri_attrs}}""#));
        assert!(html.contains(
            r#"<script src="https://cdn.redoc.ly/redoc/v2.1.5/bundles/redoc.standalone.js?m={{sri_attrs}}" integrity="sha384-redocdigest" crossorigin="anonymous"></script>"#
        ));

        let dangerous =
            ReDoc::new("javascript:alert(1)").lib_url("data:text/javascript,alert(1)");
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(dangerous))
            .await
            .take_string()
            .await
            .unwrap();

        assert!(html.contains(r#""about:blank","#));
        assert!(html.contains(r#"<script src="about:blank"></script>"#));
    }
}
