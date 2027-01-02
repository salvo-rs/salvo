use std::any::Any;
use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};

use hyper::Uri;
use hyper::body::Incoming;
use hyper::rt::{Read, Write};
use hyper::upgrade::OnUpgrade;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Builder as HyperUtilBuilder;
use hyper_util::client::legacy::Client as HyperUtilClient;
use hyper_util::client::legacy::connect::{Connect, Connection, HttpConnector};
use hyper_util::rt::TokioExecutor;
use rustls::crypto::CryptoProvider;
use salvo_core::Error;
use salvo_core::http::{ReqBody, ResBody, StatusCode, Version};
use salvo_core::rt::tokio::TokioIo;

use crate::{BoxedError, Client, HyperRequest, HyperResponse, Proxy, UpstreamProtocol, Upstreams};

#[derive(Debug)]
struct ProtocolSwitchedToH2;

impl fmt::Display for ProtocolSwitchedToH2 {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("upstream switched from HTTP/1.1 to HTTP/2 during fallback dial")
    }
}

impl StdError for ProtocolSwitchedToH2 {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FallbackPhase {
    /// Dialing for an HTTP/1.1 fallback after an HTTP/2 probe returned
    /// `UserUnsupportedVersion`. If a fresh dial negotiates HTTP/2 instead,
    /// stash that connected stream before Hyper polls the request body.
    ExpectHttp1,
    /// Sending the untouched request with HTTP/2 framing over the exact
    /// HTTP/2 stream stashed during [`Self::ExpectHttp1`].
    TakeStashedHttp2,
}

struct FallbackStreamStash {
    stashed_io: Mutex<Option<Box<dyn Any + Send>>>,
}

impl FallbackStreamStash {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stashed_io: Mutex::new(None),
        })
    }

    fn has_stashed(&self) -> bool {
        self.stashed_io
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }
}

#[derive(Clone)]
struct FallbackContext {
    phase: FallbackPhase,
    stash: Arc<FallbackStreamStash>,
}

tokio::task_local! {
    static FALLBACK_CONTEXT: FallbackContext;
}

#[derive(Clone, Debug)]
struct PreconnectedConnector<C> {
    inner: C,
}

impl<C> PreconnectedConnector<C> {
    #[inline]
    const fn new(inner: C) -> Self {
        Self { inner }
    }
}

impl<C> tower::Service<Uri> for PreconnectedConnector<C>
where
    C: tower::Service<Uri> + Clone + Send + 'static,
    C::Response: Read + Write + Connection + Unpin + Send + 'static,
    C::Error: Into<Box<dyn StdError + Send + Sync>>,
    C::Future: Send + 'static,
{
    type Response = C::Response;
    type Error = Box<dyn StdError + Send + Sync>;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let context = FALLBACK_CONTEXT.try_with(Clone::clone).ok();
        if let Some(ctx) = &context
            && ctx.phase == FallbackPhase::TakeStashedHttp2
        {
            let maybe_io = {
                let mut guard = ctx
                    .stash
                    .stashed_io
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .take()
                    .and_then(|any| match any.downcast::<C::Response>() {
                        Ok(io) => Some(*io),
                        Err(other) => {
                            *guard = Some(other);
                            None
                        }
                    })
            };
            if let Some(io) = maybe_io {
                return Box::pin(std::future::ready(Ok(io)));
            }
        }

        let mut svc = self.inner.clone();
        Box::pin(async move {
            std::future::poll_fn(|cx| svc.poll_ready(cx))
                .await
                .map_err(Into::into)?;
            let io = svc.call(dst).await.map_err(Into::into)?;
            if let Some(ctx) = context
                && ctx.phase == FallbackPhase::ExpectHttp1
                && io.connected().is_negotiated_h2()
            {
                let mut guard = ctx
                    .stash
                    .stashed_io
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.is_none() {
                    *guard = Some(Box::new(io));
                    return Err(Box::new(ProtocolSwitchedToH2) as Box<dyn StdError + Send + Sync>);
                }
            }
            Ok(io)
        })
    }
}

trait ManagedHyperTransport: Debug + Send + Sync + 'static {
    fn send_ordinary<'a>(
        &'a self,
        req: HyperRequest,
        protocol: UpstreamProtocol,
    ) -> Pin<Box<dyn Future<Output = Result<hyper::Response<Incoming>, Error>> + Send + 'a>>;
}

struct ManagedHyperClient<C> {
    inner: HyperUtilClient<PreconnectedConnector<C>, ReqBody>,
    cleartext_is_http1: bool,
}

impl<C> Debug for ManagedHyperClient<C> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManagedHyperClient")
            .field("cleartext_is_http1", &self.cleartext_is_http1)
            .finish_non_exhaustive()
    }
}

impl<C> ManagedHyperTransport for ManagedHyperClient<C>
where
    C: tower::Service<Uri> + Clone + Send + Sync + 'static,
    C::Response: Read + Write + Connection + Unpin + Send + 'static,
    C::Error: Into<Box<dyn StdError + Send + Sync>>,
    C::Future: Send + 'static,
{
    fn send_ordinary<'a>(
        &'a self,
        mut proxied_request: HyperRequest,
        protocol: UpstreamProtocol,
    ) -> Pin<Box<dyn Future<Output = Result<hyper::Response<Incoming>, Error>> + Send + 'a>> {
        Box::pin(async move {
            match protocol {
                UpstreamProtocol::Http1 => {
                    return self
                        .inner
                        .request(proxied_request)
                        .await
                        .map_err(Error::other);
                }
                UpstreamProtocol::Http2 => {
                    crate::strip_http1_framing_for_h2(proxied_request.headers_mut());
                    *proxied_request.version_mut() = Version::HTTP_2;
                    return self
                        .inner
                        .request(proxied_request)
                        .await
                        .map_err(Error::other);
                }
                UpstreamProtocol::Auto => {}
            }

            let is_known_http1 = self.cleartext_is_http1
                && proxied_request
                    .uri()
                    .scheme_str()
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http"));

            if proxied_request.version() >= Version::HTTP_2 {
                crate::strip_http1_framing_for_h2(proxied_request.headers_mut());
                return self
                    .inner
                    .request(proxied_request)
                    .await
                    .map_err(Error::other);
            }
            if is_known_http1 || !crate::has_http1_only_framing(proxied_request.headers()) {
                return self
                    .inner
                    .request(proxied_request)
                    .await
                    .map_err(Error::other);
            }

            let (mut parts, orig_body) = proxied_request.into_parts();
            let fallback_parts = parts.clone();

            crate::strip_http1_framing_for_h2(&mut parts.headers);
            parts.version = Version::HTTP_2;
            let slot = crate::ProbeBodySlot::new(orig_body);
            let probe_req = HyperRequest::from_parts(parts, slot.make_probe_req_body());

            match self.inner.request(probe_req).await {
                Ok(res) => Ok(res),
                Err(err) if crate::is_hyper_unsupported_version_error(&err) => {
                    let Some(restored_body) = slot.take_untouched() else {
                        return Err(Error::other(err));
                    };
                    // Attempt HTTP/1.1 fallback. If the probed HTTP/1.1 socket remained in the
                    // idle pool, `hyper-util` reuses it without invoking the connector. If idle
                    // pooling was disabled (`pool_max_idle_per_host(0)`) or the socket closed and
                    // a fresh dial negotiates HTTP/2, `PreconnectedConnector` stashes that exact
                    // dialed HTTP/2 stream into `stash` before `hyper` touches the body so we can
                    // strip HTTP/1.1 connection framing and send over that exact stream without
                    // a third dial.
                    let stash = FallbackStreamStash::new();
                    let h1_slot = crate::ProbeBodySlot::new(restored_body);
                    let h1_req = HyperRequest::from_parts(
                        fallback_parts.clone(),
                        h1_slot.make_probe_req_body(),
                    );
                    let expect_h1 = FallbackContext {
                        phase: FallbackPhase::ExpectHttp1,
                        stash: Arc::clone(&stash),
                    };
                    match FALLBACK_CONTEXT
                        .scope(expect_h1, self.inner.request(h1_req))
                        .await
                    {
                        Ok(res) => Ok(res),
                        Err(h1_err) if stash.has_stashed() => {
                            let Some(h2_body) = h1_slot.take_untouched() else {
                                return Err(Error::other(h1_err));
                            };
                            let mut h2_parts = fallback_parts;
                            crate::strip_http1_framing_for_h2(&mut h2_parts.headers);
                            h2_parts.version = Version::HTTP_2;
                            let h2_req = HyperRequest::from_parts(h2_parts, h2_body);
                            let take_h2 = FallbackContext {
                                phase: FallbackPhase::TakeStashedHttp2,
                                stash,
                            };
                            FALLBACK_CONTEXT
                                .scope(take_h2, self.inner.request(h2_req))
                                .await
                                .map_err(Error::other)
                        }
                        Err(h1_err) => Err(Error::other(h1_err)),
                    }
                }
                Err(err) => Err(Error::other(err)),
            }
        })
    }
}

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

#[derive(Clone, Debug)]
enum HyperBackend<C> {
    Managed(Arc<dyn ManagedHyperTransport>),
    External(Arc<HyperUtilClient<C, ReqBody>>),
}

/// A [`Client`] implementation based on [`hyper_util::client::legacy::Client`].
///
/// This client provides proxy capabilities using the Hyper HTTP client library.
/// It's lightweight and tightly integrated with the Tokio runtime.
///
/// With only `hyper-client` enabled, use [`Self::from_connector`],
/// [`Self::from_connector_with_builder`], or [`Self::new`] with a custom connector.
/// The default HTTPS connector requires `ring`, `aws-lc-rs`, or a process-level
/// rustls crypto provider installed by the application.
#[derive(Clone, Debug)]
pub struct HyperClient<C> {
    backend: HyperBackend<C>,
    // Keep Upgrade requests out of the pool that can negotiate HTTP/2.
    upgrades: Option<UpgradeClient<C>>,
    protocol: UpstreamProtocol,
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

fn try_default_https_connector(
    http1_only: bool,
) -> Result<HttpsConnector<HttpConnector>, Error> {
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
    Ok(if http1_only {
        builder.enable_http1().build()
    } else {
        builder.enable_all_versions().build()
    })
}

fn try_default_managed_transport() -> Result<Arc<dyn ManagedHyperTransport>, Error> {
    let https = try_default_https_connector(false)?;
    let connector = PreconnectedConnector::new(https);
    let inner = HyperUtilClient::builder(TokioExecutor::new()).build(connector);
    Ok(Arc::new(ManagedHyperClient {
        inner,
        cleartext_is_http1: true,
    }))
}

fn try_default_upgrade_client() -> Result<HyperUtilClient<HttpsConnector<HttpConnector>, ReqBody>, Error>
{
    let https = try_default_https_connector(true)?;
    Ok(HyperUtilClient::builder(TokioExecutor::new()).build(https))
}

impl HyperClient<HttpsConnector<HttpConnector>> {
    /// Construct a [`HyperClient`] with the default HTTPS connector without panicking
    /// when TLS root certificates or a `rustls` [`CryptoProvider`] cannot be initialized.
    pub fn try_default() -> Result<Self, Error> {
        Ok(Self {
            backend: HyperBackend::Managed(try_default_managed_transport()?),
            upgrades: Some(UpgradeClient::Eager(Arc::new(try_default_upgrade_client()?))),
            protocol: UpstreamProtocol::Auto,
        })
    }
}

impl Default for HyperClient<HttpsConnector<HttpConnector>> {
    fn default() -> Self {
        Self {
            backend: HyperBackend::Managed(
                try_default_managed_transport()
                    .expect("failed to build the default https connector for proxy hyper client"),
            ),
            upgrades: Some(UpgradeClient::Lazy(Arc::new(LazyLock::new(|| {
                try_default_upgrade_client()
                    .expect("failed to build the default https connector for proxy hyper client")
            })))),
            protocol: UpstreamProtocol::Auto,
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
    /// Use a pre-built [`HyperUtilClient`] for all requests. Its connector must support
    /// HTTP/1.1 without negotiating HTTP/2 when proxying Upgrade requests, or attach a
    /// dedicated HTTP/1.1 upgrade client via [`Self::with_upgrade_client`].
    ///
    /// When forwarding HTTP/1.1-specific trailer framing (`TE: trailers` or chunked `GET`
    /// trailers) over custom connectors that disable idle pooling (`pool_max_idle_per_host(0)`)
    /// while switching ALPN protocols across consecutive dials, prefer [`Self::from_connector`]
    /// or [`Self::from_connector_with_builder`] so framing binds directly to the dialed socket.
    #[must_use]
    pub fn new(inner: HyperUtilClient<C, ReqBody>) -> Self {
        Self {
            backend: HyperBackend::External(Arc::new(inner)),
            upgrades: None,
            protocol: UpstreamProtocol::Auto,
        }
    }

    /// Construct a [`HyperClient`] directly from a connector, binding HTTP/1.1 vs HTTP/2
    /// framing headers atomically to each dialed transport even when connection pooling is
    /// disabled or upstreams switch ALPN protocols across reconnects.
    #[must_use]
    pub fn from_connector(connector: C) -> Self
    where
        C: tower::Service<Uri> + Clone + Send + Sync + 'static,
        C::Response: Read + Write + Connection + Unpin + Send + 'static,
        C::Error: Into<Box<dyn StdError + Send + Sync>>,
        C::Future: Send + 'static,
    {
        Self::from_connector_with_builder(connector, &HyperUtilClient::builder(TokioExecutor::new()))
    }

    /// Construct a [`HyperClient`] from a connector and a custom [`HyperUtilBuilder`],
    /// binding HTTP/1.1 vs HTTP/2 framing headers atomically to each dialed transport.
    #[must_use]
    pub fn from_connector_with_builder(connector: C, builder: &HyperUtilBuilder) -> Self
    where
        C: tower::Service<Uri> + Clone + Send + Sync + 'static,
        C::Response: Read + Write + Connection + Unpin + Send + 'static,
        C::Error: Into<Box<dyn StdError + Send + Sync>>,
        C::Future: Send + 'static,
    {
        let inner = builder.build(PreconnectedConnector::new(connector));
        Self {
            backend: HyperBackend::Managed(Arc::new(ManagedHyperClient {
                inner,
                cleartext_is_http1: false,
            })),
            upgrades: None,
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

        let mut response = if request_upgrade_type.is_some() {
            match (&self.upgrades, &self.backend) {
                (Some(client), _) => client
                    .get()
                    .request(proxied_request)
                    .await
                    .map_err(Error::other)?,
                (None, HyperBackend::External(inner)) => inner
                    .request(proxied_request)
                    .await
                    .map_err(Error::other)?,
                (None, HyperBackend::Managed(managed)) => {
                    managed
                        .send_ordinary(proxied_request, UpstreamProtocol::Http1)
                        .await?
                }
            }
        } else {
            match &self.backend {
                HyperBackend::Managed(managed) => {
                    managed.send_ordinary(proxied_request, self.protocol).await?
                }
                HyperBackend::External(inner) => match self.protocol {
                    UpstreamProtocol::Http1 => inner
                        .request(proxied_request)
                        .await
                        .map_err(Error::other)?,
                    UpstreamProtocol::Http2 => {
                        crate::strip_http1_framing_for_h2(proxied_request.headers_mut());
                        *proxied_request.version_mut() = Version::HTTP_2;
                        inner
                            .request(proxied_request)
                            .await
                            .map_err(Error::other)?
                    }
                    UpstreamProtocol::Auto => {
                        if proxied_request.version() >= Version::HTTP_2 {
                            crate::strip_http1_framing_for_h2(proxied_request.headers_mut());
                            inner
                                .request(proxied_request)
                                .await
                                .map_err(Error::other)?
                        } else if !crate::has_http1_only_framing(proxied_request.headers()) {
                            inner
                                .request(proxied_request)
                                .await
                                .map_err(Error::other)?
                        } else {
                            let (mut parts, orig_body) = proxied_request.into_parts();
                            let fallback_parts = parts.clone();

                            crate::strip_http1_framing_for_h2(&mut parts.headers);
                            parts.version = Version::HTTP_2;
                            let slot = crate::ProbeBodySlot::new(orig_body);
                            let probe_req =
                                HyperRequest::from_parts(parts, slot.make_probe_req_body());

                            match inner.request(probe_req).await {
                                Ok(res) => res,
                                Err(err) if crate::is_hyper_unsupported_version_error(&err) => {
                                    let Some(restored_body) = slot.take_untouched() else {
                                        return Err(Error::other(err));
                                    };
                                    let h1_req =
                                        HyperRequest::from_parts(fallback_parts, restored_body);
                                    inner.request(h1_req).await.map_err(Error::other)?
                                }
                                Err(err) => return Err(Error::other(err)),
                            }
                        }
                    }
                },
            }
        };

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
