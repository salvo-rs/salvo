//! This crate implements necessary boiler plate code to serve Swagger UI via web server. It
//! works as a bridge for serving the OpenAPI documentation created with [`salvo`][salvo] library in the
//! Swagger UI.
//!
//! [salvo]: <https://docs.rs/salvo/>
//!
use std::borrow::Cow;

mod config;
pub mod oauth;
pub use config::Config;
pub use oauth::Config as OauthConfig;
use rust_embed::RustEmbed;
use salvo_core::http::{HeaderValue, ResBody, StatusError, header};
use salvo_core::hyper::body::Bytes;
use salvo_core::routing::redirect_to_dir_url;
use salvo_core::{Depot, Error, FlowCtrl, Handler, Request, Response, Router, async_trait};
use serde::Serialize;

use crate::html::{description_meta, escape_html, keywords_meta, sanitize_ui_url, script_safe_json};

#[derive(RustEmbed)]
#[folder = "src/swagger_ui/v5.34.0"]
struct SwaggerUiDist;

const INDEX_TMPL: &str = r#"
<!DOCTYPE html>
<html charset="UTF-8">
  <head>
    <meta charset="UTF-8">
    <title>{{title}}</title>
    {{keywords}}
    {{description}}
    <link rel="stylesheet" type="text/css" href="./swagger-ui.css" />
    <style>
    html {
        box-sizing: border-box;
        overflow: -moz-scrollbars-vertical;
        overflow-y: scroll;
    }
    *,
    *:before,
    *:after {
        box-sizing: inherit;
    }
    body {
        margin: 0;
        background: #fafafa;
    }
    </style>
  </head>

  <body>
    <div id="swagger-ui"></div>
    <script src="./swagger-ui-bundle.js" charset="UTF-8"></script>
    <script src="./swagger-ui-standalone-preset.js" charset="UTF-8"></script>
    <script>
    window.onload = function() {
        let config = {
            dom_id: '#swagger-ui',
            deepLinking: true,
            presets: [
              SwaggerUIBundle.presets.apis,
              SwaggerUIStandalonePreset
            ],
            plugins: [
              SwaggerUIBundle.plugins.DownloadUrl
            ],
            layout: "StandaloneLayout"
          };
        window.ui = SwaggerUIBundle(Object.assign(config, {{config}}));
        //{{oauth}}
    };
    </script>
  </body>
</html>
"#;

/// Implements [`Handler`] for serving Swagger UI.
#[derive(Clone, Debug)]
pub struct SwaggerUi {
    config: Config<'static>,
    /// The title of the html page. The default title is "Swagger UI".
    pub title: Cow<'static, str>,
    /// The keywords of the html page.
    pub keywords: Option<Cow<'static, str>>,
    /// The description of the html page.
    pub description: Option<Cow<'static, str>>,
}
impl SwaggerUi {
    /// Create a new [`SwaggerUi`] pointing to the given OpenAPI document URL or [`Config`].
    ///
    /// Mount the returned [`SwaggerUi`] onto a route prefix via [`SwaggerUi::into_router`].
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use salvo_oapi::swagger_ui::SwaggerUi;
    /// let swagger = SwaggerUi::new("/api-doc/openapi.json");
    /// ```
    pub fn new(config: impl Into<Config<'static>>) -> Self {
        Self {
            config: config.into(),
            title: "Swagger UI".into(),
            keywords: None,
            description: None,
        }
    }

    /// Set title of the html page. The default title is "Swagger UI".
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

    /// Add api doc [`Url`] into [`SwaggerUi`].
    ///
    /// Calling this again will add another url to the Swagger UI.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use salvo_oapi::swagger_ui::SwaggerUi;
    /// # use salvo_oapi::OpenApi;
    ///
    /// let swagger = SwaggerUi::new("/api-doc/openapi.json")
    ///     .url("/api-docs/openapi2.json");
    /// ```
    #[must_use]
    pub fn url<U: Into<Url<'static>>>(mut self, url: U) -> Self {
        self.config.push_url(url.into());
        self
    }

    /// Add multiple [`Url`]s to Swagger UI.
    ///
    /// Takes one [`Vec`] argument containing tuples of [`Url`] and [OpenApi][crate::OpenApi].
    /// It replaces the urls configured so far, and the [`Url`] marked as primary is selected
    /// when the page opens.
    ///
    /// Situations where this comes handy is when there is a need or wish to separate different parts
    /// of the api to separate api docs.
    ///
    /// # Examples
    ///
    /// Expose multiple api docs via Swagger UI.
    /// ```rust
    /// # use salvo_oapi::swagger_ui::{SwaggerUi, Url};
    /// # use salvo_oapi::OpenApi;
    ///
    /// let swagger = SwaggerUi::new("/api-docs/openapi.json")
    ///     .urls(
    ///       vec![
    ///          (Url::with_primary("api doc 1", "/api-docs/openapi.json", true)),
    ///          (Url::new("api doc 2", "/api-docs/openapi2.json"))
    ///     ]
    /// );
    /// ```
    #[must_use]
    pub fn urls(mut self, urls: Vec<Url<'static>>) -> Self {
        self.config.set_urls(urls);
        self
    }

    /// Add OAuth [`oauth::Config`] into [`SwaggerUi`].
    ///
    /// Method takes one argument which exposes the [`oauth::Config`] to the user.
    ///
    /// # Examples
    ///
    /// Enable pkce with default client_id.
    /// ```rust
    /// # use salvo_oapi::swagger_ui::{SwaggerUi, oauth};
    /// # use salvo_oapi::OpenApi;
    ///
    /// let swagger = SwaggerUi::new("/api-docs/openapi.json")
    ///     .oauth(oauth::Config::new()
    ///         .client_id("client-id")
    ///         .scopes(vec![String::from("openid")])
    ///         .use_pkce_with_authorization_code_grant(true)
    ///     );
    /// ```
    #[must_use]
    pub fn oauth(mut self, oauth: oauth::Config) -> Self {
        self.config.oauth = Some(oauth);
        self
    }

    /// Consumes the [`SwaggerUi`] and returns [`Router`] with the [`SwaggerUi`] as handler.
    pub fn into_router(self, path: impl Into<String>) -> Router {
        Router::with_path(format!("{}/{{**}}", path.into())).goal(self)
    }
}

#[async_trait]
impl Handler for SwaggerUi {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let path = req.params().tail().unwrap_or_default();
        // Redirect to dir url if path is empty and not end with '/'
        if path.is_empty() && !req.uri().path().ends_with('/') {
            redirect_to_dir_url(req.uri(), res);
            return;
        }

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
        match serve(path, &self.title, &keywords, &description, &self.config) {
            Ok(Some(file)) => {
                res.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_str(&file.content_type).expect("content type parse failed"),
                );
                res.headers_mut().insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                let bytes = match file.bytes {
                    Cow::Borrowed(bytes) => Bytes::from_static(bytes),
                    Cow::Owned(bytes) => Bytes::from(bytes),
                };
                res.body(ResBody::Once(bytes));
            }
            Ok(None) => {
                tracing::warn!(path, "swagger ui file not found");
                res.render(StatusError::not_found());
            }
            Err(e) => {
                tracing::error!(error = ?e, path, "failed to fetch swagger ui file");
                res.render(StatusError::internal_server_error());
            }
        }
    }
}

/// Rust type for Swagger UI url configuration object.
#[non_exhaustive]
#[derive(Default, Serialize, Clone, Debug)]
pub struct Url<'a> {
    name: Cow<'a, str>,
    url: Cow<'a, str>,
    #[serde(skip)]
    primary: bool,
}

impl<'a> Url<'a> {
    /// Creates a new [`Url`].
    ///
    /// Name is shown in the select dropdown when there are multiple docs in Swagger UI.
    ///
    /// Url is path which exposes the OpenAPI doc.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use salvo_oapi::swagger_ui::Url;
    /// let url = Url::new("My Api", "/api-docs/openapi.json");
    /// ```
    #[must_use]
    pub fn new(name: &'a str, url: &'a str) -> Self {
        Self {
            name: Cow::Borrowed(name),
            url: Cow::Borrowed(url),
            ..Default::default()
        }
    }

    /// Creates a new [`Url`] with the primary flag.
    ///
    /// Primary flag allows users to override the default behavior of the Swagger UI for selecting the primary
    /// doc to display. By default when there are multiple docs in Swagger UI the first one in the list
    /// will be the primary.
    ///
    /// Name is shown in the select dropdown when there are multiple docs in Swagger UI.
    ///
    /// Url is path which exposes the OpenAPI doc.
    ///
    /// # Examples
    ///
    /// Set "My Api" as primary.
    /// ```rust
    /// # use salvo_oapi::swagger_ui::Url;
    /// let url = Url::with_primary("My Api", "/api-docs/openapi.json", true);
    /// ```
    #[must_use]
    pub fn with_primary(name: &'a str, url: &'a str, primary: bool) -> Self {
        Self {
            name: Cow::Borrowed(name),
            url: Cow::Borrowed(url),
            primary,
        }
    }
}

impl<'a> From<&'a str> for Url<'a> {
    fn from(url: &'a str) -> Self {
        Self {
            url: Cow::Borrowed(url),
            ..Default::default()
        }
    }
}

impl From<String> for Url<'_> {
    fn from(url: String) -> Self {
        Self {
            url: Cow::Owned(url),
            ..Default::default()
        }
    }
}

impl From<Cow<'static, str>> for Url<'_> {
    fn from(url: Cow<'static, str>) -> Self {
        Self {
            url,
            ..Default::default()
        }
    }
}

/// Represents servable file of Swagger UI. This is used together with [`serve`] function
/// to serve Swagger UI files via web server.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct SwaggerFile<'a> {
    /// Content of the file as [`Cow`] [`slice`] of bytes.
    pub bytes: Cow<'a, [u8]>,
    /// Content type of the file e.g `"text/xml"`.
    pub content_type: String,
}

/// User friendly way to serve Swagger UI and its content via web server.
///
/// * **path** Should be the relative path to Swagger UI resource within the web server.
/// * **config** Swagger [`Config`] to use for the Swagger UI.
///
/// Typically this function is implemented _**within**_ handler what serves the Swagger UI. Handler itself must
/// match to user defined path that points to the root of the Swagger UI and match everything relatively
/// from the root of the Swagger UI _**(tail path)**_. The relative path from root of the Swagger UI
/// is used to serve [`SwaggerFile`]s. If Swagger UI is served from path `/swagger-ui/` then the `tail`
/// is everything under the `/swagger-ui/` prefix.
///
/// _There are also implementations in [examples of salvo repository][examples]._
///
/// [examples]: https://github.com/salvo-rs/salvo/tree/master/examples
pub fn serve<'a>(
    path: &str,
    title: &str,
    keywords: &str,
    description: &str,
    config: &Config<'a>,
) -> Result<Option<SwaggerFile<'a>>, Error> {
    let path = if path.is_empty() || path == "/" {
        "index.html"
    } else {
        path
    };

    let bytes = if path == "index.html" {
        let mut sanitized_config = config.clone();
        if let Some(url) = sanitized_config.url.as_mut() {
            *url = sanitize_ui_url(url).to_owned();
        }
        for item in &mut sanitized_config.urls {
            item.url = Cow::Owned(sanitize_ui_url(&item.url).to_owned());
        }
        if let Some(config_url) = sanitized_config.config_url.as_mut() {
            *config_url = sanitize_ui_url(config_url).to_owned();
        }
        if let Some(oauth2_redirect_url) = sanitized_config.oauth2_redirect_url.as_mut() {
            *oauth2_redirect_url = sanitize_ui_url(oauth2_redirect_url).to_owned();
        }
        if let Some(validator_url) = sanitized_config.validator_url.as_mut()
            && validator_url != "none"
        {
            *validator_url = sanitize_ui_url(validator_url).to_owned();
        }
        // The config is embedded into an inline `<script>` block, so escape any
        // characters that could break out of the script context (e.g. `</script>`).
        let config_json = script_safe_json(serde_json::to_string(&sanitized_config)?);

        let oauth_script = if let Some(oauth) = &config.oauth {
            let json = script_safe_json(serde_json::to_string(oauth)?);
            format!("window.ui.initOAuth({json});")
        } else {
            String::new()
        };

        // Search only the unconsumed template. Inserted values may themselves
        // contain placeholder text, including inside serialized JSON strings.
        let title = escape_html(title);
        let mut remaining = INDEX_TMPL;
        let mut index = String::with_capacity(INDEX_TMPL.len() + config_json.len());
        for (marker, value) in [
            ("{{title}}", title.as_ref()),
            ("{{keywords}}", keywords),
            ("{{description}}", description),
            ("{{config}}", &config_json),
            ("//{{oauth}}", &oauth_script),
        ] {
            let (before, after) = remaining
                .split_once(marker)
                .expect("Swagger UI template markers are present in order");
            index.push_str(before);
            index.push_str(value);
            remaining = after;
        }
        index.push_str(remaining);
        Some(Cow::Owned(index.into_bytes()))
    } else {
        SwaggerUiDist::get(path).map(|f| f.data)
    };
    let file = bytes.map(|bytes| SwaggerFile {
        bytes,
        content_type: mime_infer::from_last_extension(path)
            .first_or_octet_stream()
            .to_string(),
    });

    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_in_inserted_values_remain_literal() {
        let config = Config::with_oauth_config(
            ["//{{oauth}}"],
            oauth::Config::new().client_id("{{config}}"),
        );
        let file = serve("/", "{{keywords}}", "", "", &config).unwrap().unwrap();
        let html = String::from_utf8(file.bytes.into_owned()).unwrap();
        assert!(html.contains("<title>{{keywords}}</title>"));
        assert!(html.contains("//{{oauth}}"));
        assert_eq!(html.matches("window.ui.initOAuth(").count(), 1);
        assert!(html.contains("{{config}}"));
    }

    #[test]
    fn test_serve_index_escapes_config_for_script_context() {
        // A url containing `</script>` must not be able to break out of the inline script.
        let config = Config::new(["</script><script>alert(1)</script>"]);
        let file = serve("index.html", "title", "", "", &config)
            .expect("serve should succeed")
            .expect("index.html should be served");
        let html = String::from_utf8(file.bytes.into_owned()).expect("utf8");
        assert!(
            !html.contains("</script><script>alert(1)</script>"),
            "raw script-breaking payload must not be present"
        );
        assert!(
            html.contains("\\u003c/script\\u003e"),
            "`<` must be escaped to \\u003c inside the config json"
        );
    }

    #[tokio::test]
    async fn swagger_ui_neutralizes_executable_url_schemes_and_sets_nosniff() {
        use salvo_core::test::{ResponseExt, TestClient};

        let config = Config::new(["javascript:alert(1)"])
            .config_url("data:application/json,{}")
            .oauth2_redirect_url("vbscript:msgbox(1)")
            .validator_url("javascript:evil()");
        let swagger = SwaggerUi::new(config);
        let router = swagger.into_router("/swagger-ui");
        let mut res = TestClient::get("http://127.0.0.1:5801/swagger-ui/")
            .send(router)
            .await;
        assert_eq!(res.headers()["x-content-type-options"], "nosniff");
        let html = res.take_string().await.unwrap();
        assert!(!html.contains("javascript:"));
        assert!(!html.contains("vbscript:"));
        assert!(!html.contains("data:application/json"));
        assert!(html.contains(r#""url":"about:blank""#));
        assert!(html.contains(r#""configUrl":"about:blank""#));
        assert!(html.contains(r#""oauth2RedirectUrl":"about:blank""#));
        assert!(html.contains(r#""validatorUrl":"about:blank""#));
    }

    /// The `url`, `urls` and `urls.primaryName` settings handed to Swagger UI.
    fn documents(swagger: &SwaggerUi) -> serde_json::Value {
        let config = serde_json::to_value(&swagger.config).unwrap();
        serde_json::json!([config["url"], config["urls"], config["urls.primaryName"]])
    }

    #[test]
    fn url_adds_a_document_without_hiding_the_first_one() {
        // Swagger UI ignores `url` once `urls` is set, so every document has to be listed.
        let swagger = SwaggerUi::new("/a.json").url("/b.json").url("/c.json");
        assert_eq!(
            documents(&swagger),
            documents(&SwaggerUi::new(Config::new([
                "/a.json", "/b.json", "/c.json"
            ])))
        );
        assert_eq!(
            documents(&swagger),
            serde_json::json!([
                null,
                [
                    {"name": "/a.json", "url": "/a.json"},
                    {"name": "/b.json", "url": "/b.json"},
                    {"name": "/c.json", "url": "/c.json"}
                ],
                null
            ])
        );

        let swagger = SwaggerUi::new(Config::new([Url::new("first", "/a.json")]))
            .url(Url::with_primary("second", "/b.json", true));
        assert_eq!(
            documents(&swagger),
            serde_json::json!([
                null,
                [
                    {"name": "first", "url": "/a.json"},
                    {"name": "second", "url": "/b.json"}
                ],
                "second"
            ])
        );
    }

    #[test]
    fn urls_replaces_the_documents_and_keeps_the_primary_one() {
        let urls = || {
            vec![
                Url::new("first", "/a.json"),
                Url::with_primary("second", "/b.json", true),
            ]
        };
        let swagger = SwaggerUi::new("/unused.json").urls(urls());
        assert_eq!(
            documents(&swagger),
            documents(&SwaggerUi::new(Config::new(urls())))
        );
        assert_eq!(
            documents(&swagger),
            serde_json::json!([
                null,
                [
                    {"name": "first", "url": "/a.json"},
                    {"name": "second", "url": "/b.json"}
                ],
                "second"
            ])
        );

        // A later call does not keep the primary document of an earlier one.
        let swagger = swagger.urls(vec![Url::new("third", "/c.json"), Url::new("", "/d.json")]);
        assert_eq!(
            documents(&swagger),
            serde_json::json!([
                null,
                [
                    {"name": "third", "url": "/c.json"},
                    {"name": "/d.json", "url": "/d.json"}
                ],
                null
            ])
        );
    }

    #[test]
    fn other_settings_survive_url_changes() {
        let swagger = SwaggerUi::new(Config::new(["/a.json"]).persist_authorization(true))
            .url("/b.json")
            .urls(vec![
                Url::new("only", "/c.json"),
                Url::new("other", "/d.json"),
            ]);
        let config = serde_json::to_value(&swagger.config).unwrap();
        assert_eq!(config["persistAuthorization"], true);
        assert_eq!(config["urls"][0]["name"], "only");
    }

    #[test]
    fn embedded_dist_serves_referenced_assets_without_unused_bundles() {
        let config = Config::new(["/openapi.json"]);
        for required in [
            "index.html",
            "swagger-ui.css",
            "swagger-ui-bundle.js",
            "swagger-ui-standalone-preset.js",
            "oauth2-redirect.html",
            "oauth2-redirect.js",
        ] {
            assert!(
                serve(required, "Docs", "", "", &config).unwrap().is_some(),
                "missing required Swagger UI asset: {required}"
            );
        }
        for unreferenced in ["swagger-ui-es-bundle.js", "swagger-ui.js"] {
            assert!(
                serve(unreferenced, "Docs", "", "", &config)
                    .unwrap()
                    .is_none(),
                "unused bundle should not be embedded: {unreferenced}"
            );
        }
    }
}
