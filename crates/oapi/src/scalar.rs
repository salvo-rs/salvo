//! This crate implements necessary boiler plate code to serve Scalar via web server. It
//! works as a bridge for serving the OpenAPI documentation created with [`salvo`][salvo] library in the
//! Scalar.
//!
//! [salvo]: <https://docs.rs/salvo/>
//!
use std::borrow::Cow;

use salvo_core::writing::Text;
use salvo_core::{async_trait, Depot, FlowCtrl, Handler, Request, Response, Router};

use crate::html::{
    description_meta, escape_html, keywords_meta, render_template, sanitize_ui_url, sri_attrs,
    style_text,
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
      {{style}}
    </style>
  </head>

  <body>{{header}}
    <script id="api-reference" data-url="{{spec_url}}"></script>
    <script src="{{lib_url}}"{{sri_attrs}}></script>
  </body>
</html>
"#;

const DEFAULT_LIB_URL: &str = "https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.25.0";
const DEFAULT_LIB_INTEGRITY: &str =
    "sha384-VPR3QD7bdyIR9EHf6dRrFXz7NO0yJV7/UCVTLQ6e7a0wgzot5WaxvciVrrYOKEpU";

/// Implements [`Handler`] for serving Scalar.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct Scalar {
    /// The title of the html page. The default title is "Scalar".
    pub title: Cow<'static, str>,
    /// The version of the html page.
    pub keywords: Option<Cow<'static, str>>,
    /// The description of the html page.
    pub description: Option<Cow<'static, str>>,
    /// Custom style for the html page.
    pub style: Option<Cow<'static, str>>,
    /// Custom header for the html page.
    pub header: Option<Cow<'static, str>>,
    /// The lib url path.
    pub lib_url: Cow<'static, str>,
    /// Optional Subresource Integrity hash (e.g. `"sha384-..."`) for `lib_url`.
    pub integrity: Option<Cow<'static, str>>,
    custom_integrity: bool,
    /// The spec url path.
    pub spec_url: Cow<'static, str>,
}
impl Scalar {
    /// Create a new [`Scalar`] for given path.
    ///
    /// Path argument will expose the Scalar to the user and should be something that
    /// the underlying application framework / library supports.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use salvo_oapi::scalar::Scalar;
    /// let doc = Scalar::new("/openapi.json");
    /// ```
    #[must_use]
    pub fn new(spec_url: impl Into<Cow<'static, str>>) -> Self {
        Self {
            title: "Scalar".into(),
            keywords: None,
            description: None,
            style: Some(Cow::from(DEFAULT_STYLE)),
            header: None,
            lib_url: DEFAULT_LIB_URL.into(),
            integrity: Some(DEFAULT_LIB_INTEGRITY.into()),
            custom_integrity: false,
            spec_url: spec_url.into(),
        }
    }

    /// Set title of the html page. The default title is "Scalar".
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

    /// Consumes the [`Scalar`] and returns [`Router`] with the [`Scalar`] as handler.
    pub fn into_router(self, path: impl Into<String>) -> Router {
        Router::with_path(path.into()).goal(self)
    }
}
#[async_trait]
impl Handler for Scalar {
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
        let style = self
            .style
            .as_ref()
            .map(|s| style_text(s))
            .unwrap_or_default();
        let header = self.header.as_deref().map(escape_html).unwrap_or_default();
        let sanitized_lib_url = sanitize_ui_url(&self.lib_url);
        let effective_integrity = self.integrity.as_deref().filter(|&hash| {
            sanitized_lib_url != "about:blank"
                && (self.custom_integrity
                    || hash != DEFAULT_LIB_INTEGRITY
                    || self.lib_url == DEFAULT_LIB_URL)
        });
        let sri = sri_attrs(effective_integrity);
        let title = escape_html(&self.title);
        let spec_url = escape_html(sanitize_ui_url(&self.spec_url));
        let lib_url = escape_html(sanitized_lib_url);
        let html = render_template(
            INDEX_TMPL,
            &[
                ("{{title}}", &title),
                ("{{keywords}}", &keywords),
                ("{{description}}", &description),
                ("{{style}}", &style),
                ("{{header}}", &header),
                ("{{spec_url}}", &spec_url),
                ("{{lib_url}}", &lib_url),
                ("{{sri_attrs}}", &sri),
            ],
        );
        res.headers_mut().insert(
            salvo_core::http::header::X_CONTENT_TYPE_OPTIONS,
            salvo_core::http::HeaderValue::from_static("nosniff"),
        );
        res.render(Text::Html(html));
    }
}

const DEFAULT_STYLE: &str = r#":root {
    --theme-font: 'Inter', var(--system-fonts);
  }
  /* basic theme */
  .light-mode {
    --theme-color-1: #2c3d50;
    --theme-color-2: #38495c;
    --theme-color-3: #445569;
    --theme-color-accent: #3faf7c;

    --theme-background-1: #fff;
    --theme-background-2: #f6f6f6;
    --theme-background-3: #e7e7e7;
    --theme-background-accent: #8ab4f81f;

    --theme-border-color: rgba(0, 0, 0, 0.1);
  }
  .dark-mode {
    --theme-color-1: rgb(150, 167, 183, 1);
    --theme-color-2: rgba(150, 167, 183, 0.72);
    --theme-color-3: rgba(150, 167, 183, 0.54);
    --theme-color-accent: #329066;

    --theme-background-1: #22272e;
    --theme-background-2: #282c34;
    --theme-background-3: #343841;
    --theme-background-accent: #3290661f;

    --theme-border-color: rgba(255, 255, 255, 0.1);
  }
  /* Document header */
  .light-mode .t-doc__header {
    --header-background-1: var(--theme-background-1);
    --header-border-color: var(--theme-border-color);
    --header-color-1: var(--theme-color-1);
    --header-color-2: var(--theme-color-2);
    --header-background-toggle: var(--theme-color-3);
    --header-call-to-action-color: var(--theme-color-accent);
  }

  .dark-mode .t-doc__header {
    --header-background-1: var(--theme-background-1);
    --header-border-color: var(--theme-border-color);
    --header-color-1: var(--theme-color-1);
    --header-color-2: var(--theme-color-2);
    --header-background-toggle: var(--theme-color-3);
    --header-call-to-action-color: var(--theme-color-accent);
  }
  /* Document Sidebar */
  .light-mode .t-doc__sidebar,
  .dark-mode .t-doc__sidebar {
    --sidebar-background-1: var(--theme-background-1);
    --sidebar-item-hover-color: var(--theme-color-accent);
    --sidebar-item-hover-background: transparent;
    --sidebar-item-active-background: transparent;
    --sidebar-border-color: var(--theme-border-color);
    --sidebar-color-1: var(--theme-color-1);
    --sidebar-color-2: var(--theme-color-2);
    --sidebar-color-active: var(--theme-color-accent);
    --sidebar-search-background: transparent;
    --sidebar-search-border-color: var(--theme-border-color);
    --sidebar-search--color: var(--theme-color-3);
  }
  .light-mode .t-doc__sidebar .active_page.sidebar-heading,
  .dark-mode .t-doc__sidebar .active_page.sidebar-heading {
    background: transparent !important;
    box-shadow: inset 3px 0 0 var(--theme-color-accent);
  }

  /* advanced */
  .light-mode {
    --theme-button-1: rgb(49 53 56);
    --theme-button-1-color: #fff;
    --theme-button-1-hover: rgb(28 31 33);

    --theme-color-green: #069061;
    --theme-color-red: #ef0006;
    --theme-color-yellow: #edbe20;
    --theme-color-blue: #0082d0;
    --theme-color-orange: #fb892c;
    --theme-color-purple: #5203d1;

    --theme-scrollbar-color: rgba(0, 0, 0, 0.18);
    --theme-scrollbar-color-active: rgba(0, 0, 0, 0.36);
  }
  .dark-mode {
    --theme-button-1: #f6f6f6;
    --theme-button-1-color: #000;
    --theme-button-1-hover: #e7e7e7;

    --theme-color-green: #00b648;
    --theme-color-red: #dc1b19;
    --theme-color-yellow: #ffc90d;
    --theme-color-blue: #4eb3ec;
    --theme-color-orange: #ff8d4d;
    --theme-color-purple: #b191f9;

    --theme-scrollbar-color: var(--theme-color-accent);
    --theme-scrollbar-color-active: var(--theme-color-accent);
  }
  body {margin: 0; padding: 0;}
  .dark-mode .show-api-client-button span,
  .light-mode .show-api-client-button span,
  .light-mode .show-api-client-button svg,
  .dark-mode .show-api-client-button svg {
    color: white;
  }
  .t-doc__header .header-item-logo {
    height: 32px;
  }
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use salvo_core::test::{ResponseExt, TestClient};

    #[tokio::test]
    async fn scalar_escapes_header_and_style_end_tags() {
        let mut scalar = Scalar::new("/openapi.json");
        scalar.header = Some(r#"<img src=x onerror=alert(1)>"#.into());
        scalar.style = Some("body{color:red}</style><script>alert(1)</script>".into());
        let router = Router::new().get(scalar);

        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(router)
            .await
            .take_string()
            .await
            .unwrap();

        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
        assert!(html.contains("<\\/style><script>alert(1)<\\/script>"));
        assert!(!html.contains(r#"<img src=x onerror=alert(1)>"#));
        assert!(!html.contains("</style><script>alert(1)</script>"));
        assert!(html.contains(DEFAULT_LIB_URL));
        assert!(html.contains(DEFAULT_LIB_INTEGRITY));
    }

    #[tokio::test]
    async fn scalar_clears_default_sri_on_custom_lib_url_and_supports_without_integrity() {
        let custom = Scalar::new("/openapi.json").lib_url("/static/scalar.js");
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(custom))
            .await
            .take_string()
            .await
            .unwrap();
        assert!(html.contains(r#"<script src="/static/scalar.js"></script>"#));
        assert!(!html.contains("integrity="));

        let mut mutated = Scalar::new("/openapi.json");
        mutated.lib_url = "/static/direct-mut.js".into();
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(mutated))
            .await
            .take_string()
            .await
            .unwrap();
        assert!(html.contains(r#"<script src="/static/direct-mut.js"></script>"#));
        assert!(!html.contains("integrity="));

        // Direct assignment to `pub integrity` followed by `.lib_url(...)` must preserve the
        // caller's custom hash rather than clearing it.
        let mut field_sri = Scalar::new("/openapi.json");
        field_sri.integrity = Some("sha384-field-assigned".into());
        let field_sri = field_sri.lib_url("/static/custom-with-field-sri.js");
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(field_sri))
            .await
            .take_string()
            .await
            .unwrap();
        assert!(html.contains(
            r#"<script src="/static/custom-with-field-sri.js" integrity="sha384-field-assigned" crossorigin="anonymous"></script>"#
        ));

        let no_sri = Scalar::new("/openapi.json").without_integrity();
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(no_sri))
            .await
            .take_string()
            .await
            .unwrap();
        assert!(!html.contains("integrity="));
    }

    #[tokio::test]
    async fn scalar_renders_subresource_integrity_when_configured() {
        let scalar = Scalar::new("/openapi.json")
            .lib_url("https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.25.0")
            .integrity("sha384-testdigest");
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(scalar))
            .await
            .take_string()
            .await
            .unwrap();

        assert!(html.contains(
            r#"<script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference@1.25.0" integrity="sha384-testdigest" crossorigin="anonymous"></script>"#
        ));
    }

    #[tokio::test]
    async fn scalar_prevents_placeholder_reexpansion_and_dangerous_url_schemes() {
        let scalar = Scalar::new("/openapi.json?x={{style}}")
            .title("{{sri_attrs}}")
            .lib_url("https://cdn.jsdelivr.net/npm/@scalar/api-reference?m={{sri_attrs}}")
            .integrity("sha384-testdigest");
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(scalar))
            .await
            .take_string()
            .await
            .unwrap();

        assert!(html.contains("<title>{{sri_attrs}}</title>"));
        assert!(html.contains(r#"data-url="/openapi.json?x={{style}}""#));
        assert!(html.contains(
            r#"<script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference?m={{sri_attrs}}" integrity="sha384-testdigest" crossorigin="anonymous"></script>"#
        ));

        let dangerous = Scalar::new("javascript:alert(1)").lib_url("data:text/javascript,alert(1)");
        let html = TestClient::get("http://127.0.0.1:5801/")
            .send(Router::new().get(dangerous))
            .await
            .take_string()
            .await
            .unwrap();

        assert!(html.contains(r#"data-url="about:blank""#));
        assert!(html.contains(r#"<script src="about:blank"></script>"#));
    }
}
