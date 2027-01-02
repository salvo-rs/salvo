use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::task::{Context, Poll};

use hyper::body::{Body, Bytes, Frame, SizeHint};
use hyper::upgrade::OnUpgrade;
use reqwest::Client as InnerClient;
use salvo_core::Error;
use salvo_core::http::{ReqBody, ResBody, StatusCode, Version};
use salvo_core::rt::tokio::TokioIo;

use crate::{BoxedError, Client, HyperRequest, HyperResponse, Proxy, UpstreamProtocol, Upstreams};

/// Adapter making a `Send` + `!Sync` [`Body`] `Sync` via an uncontended [`Mutex`],
/// preserving both data and trailer frames as well as `size_hint` / `is_end_stream`
/// across [`reqwest::Body::wrap`] and [`ResBody::Boxed`].
struct SyncHttpBody<B>(Mutex<B>);

impl<B> SyncHttpBody<B> {
    #[inline]
    fn new(inner: B) -> Self {
        Self(Mutex::new(inner))
    }
}

impl<B> Body for SyncHttpBody<B>
where
    B: Body<Data = Bytes> + Send + Unpin,
    B::Error: Into<BoxedError>,
{
    type Data = Bytes;
    type Error = BoxedError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut guard = self
            .get_mut()
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Pin::new(&mut *guard)
            .poll_frame(cx)
            .map_err(Into::into)
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_end_stream()
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .size_hint()
    }
}

/// A [`Client`] implementation based on [`reqwest::Client`].
///
/// This client provides proxy capabilities using the Reqwest HTTP client.
/// Redirect following is disabled by default for proxy safety. If you need to
/// follow upstream redirects, pass a custom [`reqwest::Client`] to [`ReqwestClient::new`].
#[derive(Clone, Debug)]
pub struct ReqwestClient {
    inner: InnerClient,
    upgrades: Option<Arc<LazyLock<InnerClient>>>,
    cleartext_is_http1: bool,
    protocol: UpstreamProtocol,
}

impl<U> Proxy<U, ReqwestClient>
where
    U: Upstreams,
    U::Error: Into<BoxedError>,
{
    /// Create a new `Proxy` using the default Reqwest client.
    ///
    /// This is a convenient way to create a proxy with standard configuration.
    /// Requests forwarding NTLM or Negotiate credentials receive `400 Bad Request`
    /// because upstream connections are shared across clients.
    pub fn use_reqwest_client(upstreams: U) -> Self {
        Self::new(upstreams, ReqwestClient::default()).response_timeout(Some(std::time::Duration::from_secs(30)))
    }
}

fn default_builder(http1_only: bool) -> reqwest::ClientBuilder {
    let mut builder = InnerClient::builder();
    if http1_only {
        builder = builder.http1_only();
    }
    // Reqwest's rustls feature already prefers an installed provider and
    // falls back to AWS-LC locally. Its rustls-no-provider mode needs an
    // explicit configuration when the application has installed none.
    #[cfg(all(feature = "ring", not(feature = "aws-lc-rs")))]
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let verifier = rustls_platform_verifier::Verifier::new(provider.clone())
            .expect("failed to initialize the platform certificate verifier");
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("no supported TLS versions")
            .dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(verifier))
            .with_no_client_auth();
        if !http1_only {
            config.alpn_protocols.push(b"h2".to_vec());
        }
        config.alpn_protocols.push(b"http/1.1".to_vec());
        return builder.tls_backend_preconfigured(config);
    }
    builder
}

fn default_client(http1_only: bool) -> InnerClient {
    default_builder(http1_only)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("failed to build reqwest client")
}

impl Default for ReqwestClient {
    fn default() -> Self {
        Self {
            inner: default_client(false),
            upgrades: Some(Arc::new(LazyLock::new(|| default_client(true)))),
            cleartext_is_http1: true,
            protocol: UpstreamProtocol::Auto,
        }
    }
}

impl ReqwestClient {
    /// Returns a [`reqwest::ClientBuilder`] pre-configured with Salvo's platform TLS
    /// verifier and `redirect(Policy::none())` so upstream `3xx` responses are returned
    /// to the downstream client instead of inducing SSRF redirects inside the proxy.
    #[inline]
    #[must_use]
    pub fn builder() -> reqwest::ClientBuilder {
        default_builder(false).redirect(reqwest::redirect::Policy::none())
    }

    /// Builds a [`ReqwestClient`] from a custom [`reqwest::ClientBuilder`], forcibly
    /// disabling automatic redirects (`redirect(Policy::none())`) and attaching a
    /// dedicated HTTP/1.1 upgrade client so custom timeouts, headers, or TLS settings
    /// cannot accidentally re-enable `reqwest`'s default 10-hop redirect following.
    pub fn from_builder(builder: reqwest::ClientBuilder) -> Result<Self, reqwest::Error> {
        let inner = builder
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            inner,
            upgrades: Some(Arc::new(LazyLock::new(|| default_client(true)))),
            cleartext_is_http1: false,
            protocol: UpstreamProtocol::Auto,
        })
    }

    /// Create a new `ReqwestClient` with the given [`reqwest::Client`].
    ///
    /// # Security Warning
    ///
    /// `reqwest::Client::new()` follows up to 10 redirects across hosts by default,
    /// which can expose reverse proxies to upstream-induced SSRF. Prefer
    /// [`Self::default`] or [`Self::from_builder`] (with [`Self::builder`]), or ensure
    /// `inner` was built with `.redirect(reqwest::redirect::Policy::none())`.
    ///
    /// Configure HTTP/1.1 only for custom clients that forward Upgrade requests.
    /// Its default headers must not supply NTLM or Negotiate credentials, which
    /// Reqwest would add after the proxy has checked the request.
    #[must_use]
    pub fn new(inner: InnerClient) -> Self {
        Self {
            inner,
            upgrades: None,
            cleartext_is_http1: false,
            protocol: UpstreamProtocol::Auto,
        }
    }

    /// Set an explicit [`UpstreamProtocol`] mode to bypass automatic HTTP/2 vs HTTP/1.1
    /// framing detection when the upstream protocol is known ahead of time.
    #[inline]
    #[must_use]
    pub fn upstream_protocol(mut self, protocol: UpstreamProtocol) -> Self {
        self.protocol = protocol;
        self
    }
}

impl Client for ReqwestClient {
    type Error = salvo_core::Error;

    #[inline]
    fn upstream_protocol(&self) -> UpstreamProtocol {
        self.protocol
    }

    async fn execute(
        &self,
        mut proxied_request: HyperRequest,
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
        let upgrade_idle_timeout = proxied_request
            .extensions()
            .get::<crate::UpgradeIdleTimeout>()
            .map(|cfg| cfg.0);

        let map_to_reqwest = |req: HyperRequest| -> Result<reqwest::Request, Error> {
            req.map(|body| match body {
                ReqBody::None => reqwest::Body::default(),
                ReqBody::Once(bytes) => reqwest::Body::from(bytes),
                // `Proxy` already wraps streaming request bodies in `SanitizeTrailersBody`,
                // which strips trailer frames by default and sanitizes them when
                // `Proxy::forward_trailers(true)` is enabled. `reqwest::Body::wrap`
                // preserves both data and trailer frames as well as `Body::size_hint`.
                other => reqwest::Body::wrap(SyncHttpBody::new(other)),
            })
            .try_into()
            .map_err(Error::other)
        };

        let is_known_http1 = self.cleartext_is_http1
            && proxied_request
                .uri()
                .scheme_str()
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http"));

        let mut response = if request_upgrade_type.is_some() {
            let client = match &self.upgrades {
                Some(client) => LazyLock::force(client),
                None => &self.inner,
            };
            client
                .execute(map_to_reqwest(proxied_request)?)
                .await
                .map_err(Error::other)?
        } else {
            match self.protocol {
                UpstreamProtocol::Http1 => self
                    .inner
                    .execute(map_to_reqwest(proxied_request)?)
                    .await
                    .map_err(Error::other)?,
                UpstreamProtocol::Http2 => {
                    crate::strip_http1_framing_for_h2(proxied_request.headers_mut());
                    *proxied_request.version_mut() = Version::HTTP_2;
                    self.inner
                        .execute(map_to_reqwest(proxied_request)?)
                        .await
                        .map_err(Error::other)?
                }
                UpstreamProtocol::Auto => {
                    if proxied_request.version() >= Version::HTTP_2 {
                        crate::strip_http1_framing_for_h2(proxied_request.headers_mut());
                        self.inner
                            .execute(map_to_reqwest(proxied_request)?)
                            .await
                            .map_err(Error::other)?
                    } else if is_known_http1
                        || !crate::has_http1_only_framing(proxied_request.headers())
                    {
                        self.inner
                            .execute(map_to_reqwest(proxied_request)?)
                            .await
                            .map_err(Error::other)?
                    } else {
                        // Check the live connection's negotiated protocol dynamically without
                        // relying on a cached per-origin protocol that could become stale across
                        // reconnects, rolling upgrades, or load-balanced backends.
                        let (mut parts, orig_body) = proxied_request.into_parts();
                        let fallback_parts = parts.clone();

                        crate::strip_http1_framing_for_h2(&mut parts.headers);
                        parts.version = Version::HTTP_2;
                        let slot = crate::ProbeBodySlot::new(orig_body);
                        let probe_req: reqwest::Request =
                            hyper::Request::from_parts(parts, slot.make_probe_reqwest_body())
                                .try_into()
                                .map_err(Error::other)?;

                        match self.inner.execute(probe_req).await {
                            Ok(res) => res,
                            Err(err) if crate::is_hyper_unsupported_version_error(&err) => {
                                let Some(restored_body) = slot.take_untouched() else {
                                    return Err(Error::other(err));
                                };
                                let h1_req = HyperRequest::from_parts(fallback_parts, restored_body);
                                self.inner
                                    .execute(map_to_reqwest(h1_req)?)
                                    .await
                                    .map_err(Error::other)?
                            }
                            Err(err) => return Err(Error::other(err)),
                        }
                    }
                }
            }
        };

        let status = response.status();
        let version = response.version();
        let response_upgrade_type = if status == StatusCode::SWITCHING_PROTOCOLS {
            crate::get_upgrade_type(response.headers())
        } else {
            None
        };
        let res_headers = std::mem::take(response.headers_mut());
        let hyper_response = hyper::Response::builder().status(status).version(version);

        let mut hyper_response = if status == StatusCode::SWITCHING_PROTOCOLS {
            if crate::upgrade_types_match(
                request_upgrade_type.as_deref(),
                response_upgrade_type.as_deref(),
            ) {
                let mut response_upgraded = response.upgrade().await.map_err(|e| {
                    Error::other(format!("response does not have an upgrade extension. {e}"))
                })?;
                if let Some(request_upgraded) = request_upgraded {
                    crate::spawn_upgrade(conn_ctrl, async move {
                        match request_upgraded.await {
                            Ok(request_upgraded) => {
                                let mut request_upgraded = TokioIo::new(request_upgraded);
                                if let Err(e) = crate::copy_upgraded_tunnel(
                                    &mut response_upgraded,
                                    &mut request_upgraded,
                                    upgrade_idle_timeout,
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
            hyper_response.body(ResBody::None).map_err(Error::other)?
        } else {
            let response_body = reqwest::Body::from(response);
            let is_fixed_http1 =
                version <= Version::HTTP_11 && Body::size_hint(&response_body).exact().is_some();
            let res_body = if Body::is_end_stream(&response_body) {
                ResBody::None
            } else {
                ResBody::Boxed(Box::pin(SyncHttpBody::new(response_body)))
            };
            let mut built = hyper_response.body(res_body).map_err(Error::other)?;
            if is_fixed_http1 {
                built
                    .extensions_mut()
                    .insert(crate::FixedLengthHttp1Response);
            }
            built
        };
        *hyper_response.headers_mut() = res_headers;
        Ok(hyper_response)
    }
}

// Unit tests for Proxy
#[cfg(test)]
mod tests {
    use salvo_core::prelude::*;
    use salvo_core::test::*;

    use super::*;
    use crate::{Proxy, Upstreams};

    #[tokio::test]
    async fn test_upstreams_elect() {
        let upstreams = vec!["https://www.example.com", "https://www.example2.com"];
        let proxy = Proxy::new(upstreams.clone(), ReqwestClient::default());
        let request = Request::new();
        let depot = Depot::new();
        let elected_upstream = proxy.upstreams().elect(&request, &depot).await.unwrap();
        assert!(upstreams.contains(&elected_upstream));
    }

    #[tokio::test]
    async fn test_reqwest_client() {
        // Ignore environment proxies so even an all-features run stays local.
        let client = ReqwestClient::new(default_builder(false).no_proxy().build().unwrap());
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
                            .header("x-test-upstream", "local-reqwest")
                            .body(ResBody::from("controlled reqwest upstream body"))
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
        let router = Router::new().push(
            Router::with_path("rust/{**rest}")
                .goal(Proxy::new(vec![format!("http://{address}")], client)),
        );

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut response =
                TestClient::get("http://local.example/rust/guide/index.html?lang=en")
                    .send(router)
                    .await;
            assert_eq!(response.status_code, Some(StatusCode::CREATED));
            assert_eq!(response.headers()["x-test-upstream"], "local-reqwest");
            assert_eq!(
                response.take_string().await.unwrap(),
                "controlled reqwest upstream body"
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
        let mut handler = Proxy::new(["https://www.bing.com"], ReqwestClient::default());
        assert_eq!(handler.upstreams().len(), 1);
        assert_eq!(handler.upstreams_mut().len(), 1);
    }

    #[tokio::test]
    async fn from_builder_disables_automatic_upstream_redirects() {
        let client = ReqwestClient::from_builder(
            ReqwestClient::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::limited(5)),
        )
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let upstream = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = hyper::service::service_fn(
                |_req: hyper::Request<hyper::body::Incoming>| async move {
                    Ok::<_, std::convert::Infallible>(
                        hyper::Response::builder()
                            .status(StatusCode::FOUND)
                            .header("location", "http://169.254.169.254/latest/meta-data/")
                            .body(ResBody::None)
                            .unwrap(),
                    )
                },
            );
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });

        let router = Router::with_path("{**rest}")
            .goal(Proxy::new(vec![format!("http://{address}")], client));
        let res = TestClient::get("http://local.example/login")
            .send(router)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::FOUND));
        assert_eq!(
            res.headers()["location"],
            "http://169.254.169.254/latest/meta-data/"
        );
        upstream.await.unwrap();
    }
}
