use std::io;
use std::sync::{Arc, LazyLock};

use hyper::upgrade::OnUpgrade;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client as HyperUtilClient;
use hyper_util::client::legacy::connect::{Connect, HttpConnector};
use hyper_util::rt::TokioExecutor;
use rustls::crypto::CryptoProvider;
use salvo_core::Error;
use salvo_core::http::{ReqBody, ResBody, StatusCode};
use salvo_core::rt::tokio::TokioIo;
use tokio::io::copy_bidirectional;

use crate::{BoxedError, Client, HyperRequest, HyperResponse, Proxy, Upstreams};

#[derive(Clone, Debug)]
enum UpgradeClient<C> {
    Eager(Arc<HyperUtilClient<C, ReqBody>>),
    Lazy(Arc<LazyLock<HyperUtilClient<C, ReqBody>>>),
}

impl<C> UpgradeClient<C> {
    #[inline]
    fn get(&self) -> &HyperUtilClient<C, ReqBody> {
        match self {
            Self::Eager(client) => client,
            Self::Lazy(client) => LazyLock::force(client),
        }
    }
}

/// A [`Client`] implementation based on [`hyper_util::client::legacy::Client`].
///
/// This client provides proxy capabilities using the Hyper HTTP client library.
/// It's lightweight and tightly integrated with the Tokio runtime.
///
/// With only `hyper-client` enabled, use [`Self::new`] with a custom connector.
/// The default HTTPS connector requires `ring`, `aws-lc-rs`, or a process-level
/// rustls crypto provider installed by the application.
#[derive(Clone, Debug)]
pub struct HyperClient<C> {
    inner: HyperUtilClient<C, ReqBody>,
    // Keep Upgrade requests out of the pool that can negotiate HTTP/2.
    upgrades: Option<UpgradeClient<C>>,
}

/// Returns the [`CryptoProvider`] used to build the default HTTPS connector.
///
/// Reuses the process level provider when the application installed one, otherwise builds one
/// from this crate's `aws-lc-rs` / `ring` features without installing it globally. Passing the
/// provider explicitly keeps rustls from panicking when feature unification makes both backends
/// available at once.
///
/// Prefer AWS-LC when both backends are enabled, as in salvo_core.
fn default_crypto_provider() -> io::Result<Arc<CryptoProvider>> {
    if let Some(provider) = CryptoProvider::get_default() {
        return Ok(Arc::clone(provider));
    }

    #[cfg(all(feature = "ring", not(feature = "aws-lc-rs")))]
    {
        Ok(Arc::new(rustls::crypto::ring::default_provider()))
    }
    #[cfg(feature = "aws-lc-rs")]
    {
        Ok(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
    }
    #[cfg(not(any(feature = "ring", feature = "aws-lc-rs")))]
    {
        Err(io::Error::other(
            "install a rustls CryptoProvider or enable a proxy crypto backend before constructing the default HTTPS client",
        ))
    }
}

fn build_default_https_connector_with<T>(
    native_roots: impl FnOnce() -> io::Result<T>,
    webpki_roots: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    match native_roots() {
        Ok(connector) => Ok(connector),
        Err(error) => {
            tracing::warn!(
                error = ?error,
                "failed to load native root certificates for proxy hyper client; falling back to webpki roots"
            );
            webpki_roots()
        }
    }
}

fn try_default_client(
    http1_only: bool,
) -> Result<HyperUtilClient<HttpsConnector<HttpConnector>, ReqBody>, Error> {
    let builder = build_default_https_connector_with(
        || {
            Ok(HttpsConnectorBuilder::new()
                .with_provider_and_native_roots(default_crypto_provider()?)?
                .https_or_http())
        },
        || {
            Ok(HttpsConnectorBuilder::new()
                .with_provider_and_webpki_roots(default_crypto_provider()?)
                .map_err(io::Error::other)?
                .https_or_http())
        },
    )
    .map_err(Error::Io)?;
    let https = if http1_only {
        builder.enable_http1().build()
    } else {
        builder.enable_all_versions().build()
    };
    Ok(HyperUtilClient::builder(TokioExecutor::new()).build(https))
}

fn default_client(http1_only: bool) -> HyperUtilClient<HttpsConnector<HttpConnector>, ReqBody> {
    try_default_client(http1_only)
        .expect("failed to build the default https connector for proxy hyper client")
}

impl HyperClient<HttpsConnector<HttpConnector>> {
    /// Construct a [`HyperClient`] with the default HTTPS connector without panicking
    /// when TLS root certificates or a `rustls` [`CryptoProvider`] cannot be initialized.
    pub fn try_default() -> Result<Self, Error> {
        Ok(Self {
            inner: try_default_client(false)?,
            upgrades: Some(UpgradeClient::Eager(Arc::new(try_default_client(true)?))),
        })
    }
}

impl Default for HyperClient<HttpsConnector<HttpConnector>> {
    fn default() -> Self {
        Self {
            inner: default_client(false),
            upgrades: Some(UpgradeClient::Lazy(Arc::new(LazyLock::new(|| {
                default_client(true)
            })))),
        }
    }
}

impl<U> Proxy<U, HyperClient<HttpsConnector<HttpConnector>>>
where
    U: Upstreams,
    U::Error: Into<BoxedError>,
{
    /// Create a new `Proxy` using the default Hyper client.
    ///
    /// This is a convenient way to create a proxy with standard configuration.
    /// Requests forwarding NTLM or Negotiate credentials receive `400 Bad Request`
    /// because upstream connections are shared across clients.
    pub fn use_hyper_client(upstreams: U) -> Self {
        Self::new(upstreams, Default::default())
            .response_timeout(Some(std::time::Duration::from_secs(30)))
    }

    /// Fallibly create a new `Proxy` using [`HyperClient::try_default`].
    pub fn try_use_hyper_client(upstreams: U) -> Result<Self, Error> {
        Ok(Self::new(upstreams, HyperClient::try_default()?)
            .response_timeout(Some(std::time::Duration::from_secs(30))))
    }
}

impl<C> HyperClient<C> {
    /// Use a custom client for all requests. Its connector must support HTTP/1.1
    /// without negotiating HTTP/2 when proxying Upgrade requests, or attach a
    /// dedicated HTTP/1.1 upgrade client via [`Self::with_upgrade_client`].
    #[must_use]
    pub fn new(inner: HyperUtilClient<C, ReqBody>) -> Self {
        Self {
            inner,
            upgrades: None,
        }
    }

    /// Attach a dedicated HTTP/1.1 client used exclusively for requests carrying an
    /// `Upgrade` header, keeping protocol upgrades out of an HTTP/2-capable connection pool.
    #[must_use]
    pub fn with_upgrade_client(mut self, upgrades: HyperUtilClient<C, ReqBody>) -> Self {
        self.upgrades = Some(UpgradeClient::Eager(Arc::new(upgrades)));
        self
    }
}

impl<C> Client for HyperClient<C>
where
    C: Connect + Clone + Send + Sync + 'static,
{
    type Error = salvo_core::Error;

    async fn execute(
        &self,
        proxied_request: HyperRequest,
        request_upgraded: Option<OnUpgrade>,
    ) -> Result<HyperResponse, Self::Error> {
        if let Some(response) = crate::reject_connection_bound_auth(proxied_request.headers()) {
            return Ok(response);
        }
        let request_upgrade_type = crate::get_upgrade_type(proxied_request.headers());
        let conn_ctrl = proxied_request
            .extensions()
            .get::<salvo_core::conn::ConnCtrl>()
            .cloned();

        let client = match (&self.upgrades, &request_upgrade_type) {
            (Some(client), Some(_)) => client.get(),
            _ => &self.inner,
        };
        let mut response = client
            .request(proxied_request)
            .await
            .map_err(Error::other)?;

        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            let response_upgrade_type = crate::get_upgrade_type(response.headers());
            if crate::upgrade_types_match(
                request_upgrade_type.as_deref(),
                response_upgrade_type.as_deref(),
            ) {
                let response_upgraded = hyper::upgrade::on(&mut response).await?;
                if let Some(request_upgraded) = request_upgraded {
                    crate::spawn_upgrade(conn_ctrl, async move {
                        match request_upgraded.await {
                            Ok(request_upgraded) => {
                                let mut request_upgraded = TokioIo::new(request_upgraded);
                                let mut response_upgraded = TokioIo::new(response_upgraded);
                                if let Err(e) = copy_bidirectional(
                                    &mut response_upgraded,
                                    &mut request_upgraded,
                                )
                                .await
                                {
                                    tracing::error!(error = ?e, "copying between upgraded connections failed");
                                }
                            }
                            Err(e) => {
                                tracing::error!(error = ?e, "upgrade request failed");
                            }
                        }
                    });
                } else {
                    return Err(Error::other("request does not have an upgrade extension"));
                }
            } else {
                return Err(Error::other("upgrade type mismatch"));
            }
        }
        Ok(response.map(ResBody::Hyper))
    }
}

// Unit tests for Proxy
#[cfg(test)]
mod tests {
    use std::io;

    use salvo_core::prelude::*;
    use salvo_core::test::*;

    use super::*;
    use crate::{Proxy, Upstreams};

    #[test]
    fn test_default_connector_falls_back_to_webpki_roots() {
        let connector = build_default_https_connector_with(
            || Err(io::Error::other("missing native roots")),
            || {
                Ok(HttpsConnectorBuilder::new()
                    .with_provider_and_webpki_roots(default_crypto_provider()?)
                    .map_err(io::Error::other)?
                    .https_or_http()
                    .enable_all_versions()
                    .build())
            },
        )
        .expect("webpki roots fallback should succeed");

        let _client =
            HyperClient::new(HyperUtilClient::builder(TokioExecutor::new()).build(connector));
    }

    #[tokio::test]
    async fn test_upstreams_elect() {
        let upstreams = vec!["https://www.example.com", "https://www.example2.com"];
        let proxy = Proxy::new(upstreams.clone(), HyperClient::default());
        let request = Request::new();
        let depot = Depot::new();
        let elected_upstream = proxy.upstreams().elect(&request, &depot).await.unwrap();
        assert!(upstreams.contains(&elected_upstream));
    }

    #[tokio::test]
    async fn test_hyper_client() {
        struct UpstreamTask(tokio::task::JoinHandle<()>);
        impl Drop for UpstreamTask {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut upstream = UpstreamTask(tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = hyper::service::service_fn(
                |req: hyper::Request<hyper::body::Incoming>| async move {
                    assert_eq!(req.method(), hyper::Method::GET);
                    assert_eq!(req.uri().path(), "/guide/index.html");
                    assert_eq!(req.uri().query(), Some("lang=en"));
                    Ok::<_, std::convert::Infallible>(
                        hyper::Response::builder()
                            .status(StatusCode::CREATED)
                            .header("content-type", "text/plain")
                            .header("x-test-upstream", "local-hyper")
                            .body(ResBody::from("controlled hyper upstream body"))
                            .unwrap(),
                    )
                },
            );
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await
                .unwrap();
        }));
        let router = Router::new().push(Router::with_path("rust/{**rest}").goal(Proxy::new(
            vec![format!("http://{address}")],
            HyperClient::default(),
        )));

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut response =
                TestClient::get("http://local.example/rust/guide/index.html?lang=en")
                    .send(router)
                    .await;
            assert_eq!(response.status_code, Some(StatusCode::CREATED));
            assert_eq!(response.headers()["x-test-upstream"], "local-hyper");
            assert_eq!(
                response.take_string().await.unwrap(),
                "controlled hyper upstream body"
            );
        })
        .await
        .expect("local proxy round trip timed out");
        tokio::time::timeout(std::time::Duration::from_secs(10), &mut upstream.0)
            .await
            .expect("local upstream did not finish")
            .unwrap();
    }

    #[test]
    fn test_others() {
        let mut handler = Proxy::new(["https://www.bing.com"], HyperClient::default());
        assert_eq!(handler.upstreams().len(), 1);
        assert_eq!(handler.upstreams_mut().len(), 1);
    }
}
