//! OIDC (OpenID Connect) support.
//!
//! JWKS age combines response Date/Age, transfer time, and monotonic residence.
//! Default reuse ends after 1 second fresh plus at most 60 seconds on refresh
//! failure. Each response duration is capped at 30 days (at most 60 days total).
//! `no-cache`/`no-store` require per-use validation and never use stale keys;
//! `must-revalidate` disables stale reuse. See the crate README for the provider
//! key-removal contract and [`OidcDecoder::revalidation_interval`] for the
//! separate, fail-closed refresh budget.

use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use cache::CacheRestrictions;
use http_body_util::{BodyExt, Full, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::dns::Name;
use hyper_util::rt::TokioExecutor;
use jsonwebtoken::jwk::{
    AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, DecodingKey, TokenData, Validation};
use salvo_core::Depot;
use salvo_core::http::header::{AGE, CACHE_CONTROL};
use salvo_core::http::headers::{Date, HeaderMapExt};
use salvo_core::http::uri::{Scheme, Uri};
use salvo_core::http::{HeaderMap, HeaderValue, StatusCode};
use salvo_core::hyper::Request as HyperRequest;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::{Notify, RwLock};
use tokio::time::timeout;

use super::{JwtAuthDecoder, JwtAuthError};

mod cache;
#[cfg(test)]
mod freshness_tests;

pub use cache::{CachePolicy, CacheState, JwkSetStore, UpdateAction};

pub(super) type HyperClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;
type SsrfGuardedHyperClient =
    Client<HttpsConnector<SsrfSafeHttpConnector>, Full<Bytes>>;

#[derive(Clone, Debug)]
enum OidcHttpClient {
    Standard(HyperClient),
    SsrfProtected(SsrfGuardedHyperClient),
}

impl OidcHttpClient {
    async fn get(
        &self,
        uri: Uri,
    ) -> Result<
        salvo_core::hyper::Response<salvo_core::hyper::body::Incoming>,
        hyper_util::client::legacy::Error,
    > {
        match self {
            Self::Standard(client) => client.get(uri).await,
            Self::SsrfProtected(client) => client.get(uri).await,
        }
    }

    async fn request(
        &self,
        req: HyperRequest<Full<Bytes>>,
    ) -> Result<
        salvo_core::hyper::Response<salvo_core::hyper::body::Incoming>,
        hyper_util::client::legacy::Error,
    > {
        match self {
            Self::Standard(client) => client.request(req).await,
            Self::SsrfProtected(client) => client.request(req).await,
        }
    }
}

#[derive(Debug)]
struct DisallowedOidcAddressError(String);

impl fmt::Display for DisallowedOidcAddressError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "OIDC target resolved to non-global IP address: {}",
            self.0
        )
    }
}

impl std::error::Error for DisallowedOidcAddressError {}

pub(crate) fn has_disallowed_address_cause(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(cause) = current {
        if cause.is::<DisallowedOidcAddressError>() {
            return true;
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && let Some(inner) = io_err.get_ref()
            && (inner.is::<DisallowedOidcAddressError>() || has_disallowed_address_cause(inner))
        {
            return true;
        }
        current = cause.source();
    }
    false
}

pub(crate) fn is_globally_routable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_globally_routable_ipv4(v4),
        IpAddr::V6(v6) => is_globally_routable_ipv6(v6),
    }
}

/// Returns `true` only for unicast IPv4 destinations marked `Globally Reachable: True`
/// under the IANA IPv4 Special-Purpose Address Registry (mirroring `Ipv4Addr::is_global`
/// while also rejecting multicast `224.0.0.0/4`).
fn is_globally_routable_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    if octets[0] == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
    {
        return false;
    }
    // RFC 6598 Shared Address Space (CGNAT): 100.64.0.0/10
    if octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000 {
        return false;
    }
    // RFC 6890 IETF Protocol Assignments: 192.0.0.0/24, excluding globally reachable
    // PCP Anycast (192.0.0.9/32, RFC 7723) and TURN Anycast (192.0.0.10/32, RFC 8155).
    if octets[0] == 192 && octets[1] == 0 && octets[2] == 0 && octets[3] != 9 && octets[3] != 10 {
        return false;
    }
    // RFC 6751 6a44-relay anycast: 192.88.99.2/32 (`Globally Reachable: False`).
    if octets == [192, 88, 99, 2] {
        return false;
    }
    // RFC 2544 Benchmarking: 198.18.0.0/15
    if octets[0] == 198 && (octets[1] & 0b1111_1110) == 18 {
        return false;
    }
    // Reserved for future use (Class E): 240.0.0.0/4
    if (octets[0] & 0b1111_0000) == 240 {
        return false;
    }
    true
}

/// Returns `true` only for unicast IPv6 destinations marked `Globally Reachable: True`
/// under the IANA IPv6 Special-Purpose Address Registry (mirroring `Ipv6Addr::is_global`,
/// plus rejecting multicast `ff00::/8`, deprecated IPv4-compatible `::/96`, deprecated
/// site-local `fec0::/10`, and `64:ff9b::/96` NAT64 addresses embedding non-global IPv4).
fn is_globally_routable_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
    {
        return false;
    }
    let segs = ip.segments();
    // IPv4-mapped (`::ffff:0:0/96`, IANA `Globally Reachable: False`) and deprecated
    // IPv4-compatible (`::/96`, RFC 4291 §2.5.5.1) addresses.
    if matches!(segs, [0, 0, 0, 0, 0, 0 | 0xffff, _, _]) {
        return false;
    }
    // RFC 6052 Well-Known NAT64 Prefix (`64:ff9b::/96`) is globally reachable only when
    // its embedded IPv4 destination (bits 96..127) is itself globally routable.
    if matches!(segs, [0x0064, 0xff9b, 0, 0, 0, 0, _, _]) {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        );
        return is_globally_routable_ipv4(embedded);
    }
    // RFC 8215 Local-Use IPv4/IPv6 Translation Prefix (`64:ff9b:1::/48`).
    if matches!(segs, [0x0064, 0xff9b, 0x0001, ..]) {
        return false;
    }
    // RFC 6666 Discard-Only (`100::/64`) and RFC 9780 Dummy IPv6 Prefix (`100:0:0:1::/64`).
    if matches!(segs, [0x0100, 0, 0, 0 | 1, ..]) {
        return false;
    }
    // RFC 2928 IETF Protocol Assignments (`2001::/23`): non-globally reachable (including
    // Teredo `2001::/32`, Benchmarking `2001:2::/48`, and deprecated ORCHID `2001:10::/28`)
    // except for explicit IANA `Globally Reachable: True` sub-allocations.
    if segs[0] == 0x2001 && segs[1] < 0x0200 {
        let raw = u128::from_be_bytes(ip.octets());
        let allowed_suballocation =
            // PCP Anycast (`2001:1::1/128`, RFC 7723), TURN Anycast (`2001:1::2/128`, RFC 8155),
            // and DNS-SD SRP Anycast (`2001:1::3/128`, RFC 9665).
            matches!(
                raw,
                0x2001_0001_0000_0000_0000_0000_0000_0001
                    ..=0x2001_0001_0000_0000_0000_0000_0000_0003
            )
            // AMT (`2001:3::/32`, RFC 7450)
            || segs[1] == 0x0003
            // AS112-v6 (`2001:4:112::/48`, RFC 7535)
            || (segs[1] == 0x0004 && segs[2] == 0x0112)
            // ORCHIDv2 (`2001:20::/28`, RFC 7343) and DETs (`2001:30::/28`, RFC 9374)
            || matches!(segs[1], 0x0020..=0x003f);
        return allowed_suballocation;
    }
    // Documentation prefixes: RFC 3849 (`2001:db8::/32`) and RFC 9637 (`3fff::/20`).
    if matches!(segs, [0x2001, 0x0db8, ..] | [0x3fff, 0..=0x0fff, ..]) {
        return false;
    }
    // RFC 3056 6to4 (`2002::/16`, IANA `Globally Reachable: N/A`).
    if segs[0] == 0x2002 {
        return false;
    }
    // RFC 9602 Segment Routing (SRv6) SIDs (`5f00::/16`).
    if segs[0] == 0x5f00 {
        return false;
    }
    // RFC 3879 deprecated Site-Local Unicast (`fec0::/10`).
    if (segs[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    true
}

#[derive(Clone, Debug, Default)]
struct SsrfSafeResolver;

impl tower::Service<Name> for SsrfSafeResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = std::io::Error;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("OIDC host {host} resolved to zero addresses"),
                ));
            }
            for addr in &addrs {
                if !is_globally_routable_ip(addr.ip()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        DisallowedOidcAddressError(format!("{host} -> {}", addr.ip())),
                    ));
                }
            }
            Ok(addrs.into_iter())
        })
    }
}

#[derive(Clone, Debug)]
struct SsrfSafeHttpConnector {
    inner: HttpConnector<SsrfSafeResolver>,
}

impl SsrfSafeHttpConnector {
    fn new() -> Self {
        let mut inner = HttpConnector::new_with_resolver(SsrfSafeResolver);
        inner.enforce_http(false);
        Self { inner }
    }
}

impl tower::Service<Uri> for SsrfSafeHttpConnector {
    type Response = <HttpConnector<SsrfSafeResolver> as tower::Service<Uri>>::Response;
    type Error = std::io::Error;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner
            .poll_ready(cx)
            .map_err(std::io::Error::other)
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        if let Some(host) = dst.host() {
            let bare = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            if bare.contains('%') {
                let rejected = host.to_owned();
                return Box::pin(async move {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        DisallowedOidcAddressError(rejected),
                    ))
                });
            }
            if let Ok(ip) = bare.parse::<IpAddr>()
                && !is_globally_routable_ip(ip)
            {
                let rejected = ip.to_string();
                return Box::pin(async move {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        DisallowedOidcAddressError(rejected),
                    ))
                });
            }
        }
        let fut = self.inner.call(dst);
        Box::pin(async move {
            fut.await.map_err(|err| {
                if has_disallowed_address_cause(&err) {
                    std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        DisallowedOidcAddressError(err.to_string()),
                    )
                } else {
                    std::io::Error::other(err)
                }
            })
        })
    }
}

const OIDC_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const OIDC_CONFIG_MAX_BYTES: usize = 64 * 1024;
const OIDC_JWKS_MAX_BYTES: usize = 1024 * 1024;
const OIDC_DISCOVERY_MAX_AGE: Duration = Duration::from_secs(3600);
// Freshness is independent from refresh admission. Sequential unknown kids and
// responses requiring per-use validation must not amplify provider traffic.
const OIDC_REVALIDATION_INTERVAL: Duration = Duration::from_secs(1);
const OIDC_NEGATIVE_KID_MAX_TTL: Duration = Duration::from_secs(60);

fn default_http_client() -> Result<HyperClient, JwtAuthError> {
    let https = HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(default_rustls_crypto_provider())
        .map_err(|error| JwtAuthError::NativeRootCerts(error.to_string()))?
        .https_only()
        .enable_http1()
        // Also negotiate HTTP/2: some IdP discovery/JWKS endpoints (often behind a
        // CDN) prefer or require h2 via ALPN, and http1-only would fail the handshake.
        .enable_http2()
        .build();
    Ok(Client::builder(TokioExecutor::new()).build(https))
}

fn ssrf_protected_http_client() -> Result<SsrfGuardedHyperClient, JwtAuthError> {
    let https = HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(default_rustls_crypto_provider())
        .map_err(|error| JwtAuthError::NativeRootCerts(error.to_string()))?
        .https_only()
        .enable_http1()
        .enable_http2()
        .wrap_connector(SsrfSafeHttpConnector::new());
    Ok(Client::builder(TokioExecutor::new()).build(https))
}

fn default_rustls_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    if let Some(provider) = rustls::crypto::CryptoProvider::get_default() {
        return Arc::clone(provider);
    }

    #[cfg(feature = "aws-lc-rs")]
    {
        Arc::new(rustls::crypto::aws_lc_rs::default_provider())
    }
    #[cfg(all(not(feature = "aws-lc-rs"), feature = "ring"))]
    {
        Arc::new(rustls::crypto::ring::default_provider())
    }
    #[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))]
    unreachable!("a crypto provider feature is required")
}

fn resolve_or_else<T, E>(
    provided: Option<T>,
    build_default: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    match provided {
        Some(value) => Ok(value),
        None => build_default(),
    }
}

/// Decodes JWTs using OpenID Connect discovery and JWKS.
#[derive(Clone)]
pub struct OidcDecoder {
    issuer: String,
    http_client: OidcHttpClient,
    reject_non_global_ips: bool,
    jwks_uri: Arc<RwLock<Option<(Uri, Instant)>>>,
    cache: Arc<RwLock<JwkSetStore>>,
    cache_state: Arc<CacheState>,
    notifier: Arc<Notify>,
    revalidation_interval: Duration,
}

impl Debug for OidcDecoder {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcDecoder")
            .field("issuer", &self.issuer)
            .field("http_client", &self.http_client)
            .field("reject_non_global_ips", &self.reject_non_global_ips)
            .field("cache_state", &self.cache_state)
            .finish()
    }
}

impl JwtAuthDecoder for OidcDecoder {
    type Error = JwtAuthError;

    /// Validates a JWT, returning the claims deserialized into type `T`.
    async fn decode<C>(&self, token: &str, _depot: &mut Depot) -> Result<TokenData<C>, Self::Error>
    where
        C: DeserializeOwned + Clone,
    {
        // Early return error conditions before acquiring a read lock
        let header = jsonwebtoken::decode_header(token)?;
        let kid = header.kid.ok_or(JwtAuthError::MissingKid)?;

        let decoding_key = self.get_kid_retry(kid).await?;
        let decoded = decoding_key.decode(token)?;
        Ok(decoded)
    }

    fn is_transient_error(error: &Self::Error) -> bool {
        error.is_transient_upstream_error()
    }
}

/// A builder for `OidcDecoder`.
pub struct DecoderBuilder<T>
where
    T: AsRef<str>,
{
    /// The issuer URL of the token. eg: `https://xx-xx.clerk.accounts.dev`
    pub issuer: T,
    /// The http client for the decoder.
    pub http_client: Option<HyperClient>,
    /// The validation options for the decoder.
    pub validation: Option<Validation>,
    /// The expected OIDC token audiences.
    pub audiences: Option<Vec<String>>,
    /// Whether to accept symmetric (`kty: "oct"` / HS*) keys served by
    /// the JWKS endpoint. Disabled by default.
    pub allow_symmetric_jwks: bool,
    /// Whether to enforce `https://` and reject non-global IP targets (loopback,
    /// RFC 1918 private, RFC 4193 ULA, link-local / cloud metadata `169.254.0.0/16`
    /// and `fe80::/10`, CGNAT, NAT64-embedded private IPs, and DNS rebinding to
    /// non-global addresses). Enabled (`true`) by default; use
    /// [`Self::allow_non_global_ips`]`(true)` (or [`Self::reject_non_global_ips`]`(false)`)
    /// to opt out for trusted internal enterprise IdPs or custom HTTP clients.
    pub reject_non_global_ips: bool,
}
impl<T: AsRef<str>> Debug for DecoderBuilder<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecoderBuilder")
            .field("http_client", &self.http_client)
            .field("validation", &self.validation)
            .field("audiences", &self.audiences)
            .field("allow_symmetric_jwks", &self.allow_symmetric_jwks)
            .field("reject_non_global_ips", &self.reject_non_global_ips)
            .finish()
    }
}
impl<T> DecoderBuilder<T>
where
    T: AsRef<str>,
{
    /// Create a new `DecoderBuilder`.
    #[must_use]
    pub fn new(issuer: T) -> Self {
        Self {
            issuer,
            http_client: None,
            validation: None,
            audiences: None,
            allow_symmetric_jwks: false,
            reject_non_global_ips: true,
        }
    }
    /// Set a custom HTTP client for the decoder.
    ///
    /// Because a custom [`HyperClient`] supplies its own connector and DNS resolver, it cannot
    /// be combined with the default [`Self::reject_non_global_ips`]`(true)` SSRF guard unless
    /// you explicitly acknowledge opting out via [`Self::allow_non_global_ips`]`(true)` (or
    /// [`Self::reject_non_global_ips`]`(false)`).
    #[must_use]
    pub fn http_client(mut self, client: HyperClient) -> Self {
        self.http_client = Some(client);
        self
    }
    /// Set the validation options for the decoder.
    ///
    /// The algorithm allowlist is honored as well. Without explicit validation
    /// options, the allowed algorithms are restricted by each trusted JWK's key
    /// type, curve and optional `alg`; symmetric keys still require
    /// [`Self::allow_symmetric_jwks`].
    #[must_use]
    pub fn validation(mut self, validation: Validation) -> Self {
        self.validation = Some(validation);
        self
    }

    /// Set the expected OIDC token audience.
    #[must_use]
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.audiences = Some(vec![audience.into()]);
        self
    }

    /// Set the expected OIDC token audiences.
    #[must_use]
    pub fn audiences<I, S>(mut self, audiences: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.audiences = Some(audiences.into_iter().map(Into::into).collect());
        self
    }

    /// Allow symmetric (`kty: "oct"` / HS*) keys to be loaded from the
    /// JWKS endpoint.
    ///
    /// **Disabled by default.** OIDC JWKS endpoints normally publish only
    /// asymmetric public keys (RSA / EC / OKP). Accepting symmetric keys
    /// widens the trust surface — a leaked or substituted shared secret
    /// would let an attacker mint tokens the decoder accepts. Enable this
    /// only when the issuer is known to publish HS* keys and is trusted
    /// to keep them secret.
    #[must_use]
    pub fn allow_symmetric_jwks(mut self, allow: bool) -> Self {
        self.allow_symmetric_jwks = allow;
        self
    }

    /// Enforce `https://` and reject non-global IP targets (including loopback,
    /// RFC 1918 private networks, RFC 4193 unique-local IPv6, link-local / cloud
    /// metadata `169.254.0.0/16` & `fe80::/10`, CGNAT `100.64.0.0/10`, NAT64-embedded
    /// non-global IPv4, and DNS responses resolving to any non-global address) on
    /// both OIDC discovery and JWKS fetches.
    ///
    /// **Enabled (`true`) by default.** Call `.reject_non_global_ips(false)` or
    /// [`Self::allow_non_global_ips`]`(true)` only for trusted internal/private-network
    /// enterprise OIDC providers or when supplying a custom [`Self::http_client`].
    #[must_use]
    pub fn reject_non_global_ips(mut self, reject: bool) -> Self {
        self.reject_non_global_ips = reject;
        self
    }

    /// Explicitly allow non-global IP destinations and plain `http://` discovery/JWKS
    /// URLs (inverse of [`Self::reject_non_global_ips`]) for trusted internal enterprise
    /// IdPs or custom [`Self::http_client`] transports.
    #[must_use]
    pub fn allow_non_global_ips(self, allow: bool) -> Self {
        self.reject_non_global_ips(!allow)
    }

    /// Build a `OidcDecoder`.
    pub async fn build(self) -> Result<OidcDecoder, JwtAuthError> {
        let Self {
            issuer,
            http_client,
            validation,
            audiences,
            allow_symmetric_jwks,
            reject_non_global_ips,
        } = self;
        if reject_non_global_ips && http_client.is_some() {
            return Err(JwtAuthError::IncompatibleOidcClientConfig);
        }
        let raw_issuer = issuer.as_ref();
        let _ = parse_validated_oidc_uri_with_policy(
            raw_issuer,
            reject_non_global_ips,
            reject_non_global_ips,
        )?;

        // Create an empty JWKS to initialize our Cache
        let jwks = JwkSet { keys: Vec::new() };

        let validation = configure_oidc_validation(
            validation.unwrap_or_else(default_oidc_validation),
            raw_issuer,
            audiences,
        )?;
        let issuer = raw_issuer.to_owned();
        let cache = Arc::new(RwLock::new(
            JwkSetStore::new(jwks, CachePolicy::default(), validation)
                .with_allow_symmetric_jwks(allow_symmetric_jwks),
        ));
        let cache_state = Arc::new(CacheState::new());
        let http_client = if reject_non_global_ips {
            OidcHttpClient::SsrfProtected(ssrf_protected_http_client()?)
        } else {
            OidcHttpClient::Standard(resolve_or_else(http_client, default_http_client)?)
        };
        let decoder = OidcDecoder {
            issuer,
            http_client,
            reject_non_global_ips,
            jwks_uri: Arc::new(RwLock::new(None)),
            cache,
            cache_state,
            notifier: Arc::new(Notify::new()),
            revalidation_interval: OIDC_REVALIDATION_INTERVAL,
        };
        decoder.update_cache().await?;
        Ok(decoder)
    }
}

impl OidcDecoder {
    /// Sets the minimum interval between on-demand JWKS revalidation attempts.
    ///
    /// Defaults to one second, including after failures. When `no-cache` or
    /// `no-store` requires validation for each use, a request unable to acquire
    /// this budget fails closed instead of reusing an unvalidated key. Set zero
    /// only when the provider can tolerate per-request network validation.
    #[must_use]
    pub fn revalidation_interval(mut self, interval: Duration) -> Self {
        self.revalidation_interval = interval;
        self
    }

    /// Create a new `OidcDecoder`.
    pub fn new(
        issuer: impl AsRef<str>,
        audience: impl Into<String>,
    ) -> impl Future<Output = Result<Self, JwtAuthError>> {
        Self::builder(issuer).audience(audience).build()
    }

    /// Create a new `DecoderBuilder`.
    pub fn builder<T>(issuer: T) -> DecoderBuilder<T>
    where
        T: AsRef<str>,
    {
        DecoderBuilder::new(issuer)
    }

    fn config_url(&self) -> String {
        format!(
            "{}/.well-known/openid-configuration",
            self.issuer.trim_end_matches('/')
        )
    }
    async fn get_config(&self) -> Result<OidcConfig, JwtAuthError> {
        let config_uri = parse_validated_oidc_uri_with_policy(
            &self.config_url(),
            self.reject_non_global_ips,
            self.reject_non_global_ips,
        )?;
        let res = timeout(OIDC_HTTP_TIMEOUT, self.http_client.get(config_uri))
            .await
            .map_err(|_| JwtAuthError::OidcHttpTimeout)??;
        if !res.status().is_success() {
            return Err(JwtAuthError::OidcHttpStatus(res.status()));
        }
        let body = collect_limited_body(res.into_body(), OIDC_CONFIG_MAX_BYTES).await?;
        let config: OidcConfig = serde_json::from_slice(&body)?;
        // Bind the discovered key set to the exact configured issuer. In
        // particular, normalizing a trailing slash can cross issuer boundaries.
        if config.issuer != self.issuer {
            return Err(JwtAuthError::DiscoverError);
        }
        Ok(config)
    }
    async fn discover_jwks_uri(&self) -> Result<Uri, JwtAuthError> {
        let config = self.get_config().await?;
        let uri = validate_discovered_jwks_uri_with_policy(
            &self.issuer,
            &config.jwks_uri,
            self.reject_non_global_ips,
        )?;
        *self.jwks_uri.write().await = Some((uri.clone(), Instant::now()));
        Ok(uri)
    }

    async fn resolve_jwks_uri(&self) -> Result<(Uri, bool), JwtAuthError> {
        {
            let cached = self.jwks_uri.read().await;
            if let Some((uri, fetched_at)) = cached.as_ref()
                && fetched_at.elapsed() < OIDC_DISCOVERY_MAX_AGE
            {
                return Ok((uri.clone(), true));
            }
        }
        Ok((self.discover_jwks_uri().await?, false))
    }

    async fn fetch_jwks_response(
        &self,
        uri: Uri,
    ) -> Result<(salvo_core::hyper::Response<salvo_core::hyper::body::Incoming>, Instant), JwtAuthError>
    {
        tracing::debug!("Requesting JWKS From Uri: {uri}");
        let request_started = Instant::now();
        let mut request = HyperRequest::new(Full::new(Bytes::new()));
        *request.uri_mut() = uri;
        request
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        let res = timeout(OIDC_HTTP_TIMEOUT, self.http_client.request(request))
            .await
            .map_err(|_| JwtAuthError::OidcHttpTimeout)??;
        Ok((res, request_started))
    }

    /// Triggers an HTTP Request to get a fresh `JwkSet`
    async fn get_jwks(&self) -> Result<JwkSetFetch, JwtAuthError> {
        let (uri, from_cache) = self.resolve_jwks_uri().await?;
        let (res, request_started) = self.fetch_jwks_request_with_fallback(uri, from_cache).await?;
        if !res.status().is_success() {
            return Err(JwtAuthError::OidcHttpStatus(res.status()));
        }

        let (policy, restrictions) =
            CachePolicy::from_response_values(res.headers().get_all(CACHE_CONTROL).iter());
        let headers = res.headers().clone();
        let jwks = collect_limited_body(res.into_body(), OIDC_JWKS_MAX_BYTES).await?;

        // RFC 9111 section 4.2.3: freshness is measured from origin validation,
        // not from receipt of an already aged response from an intermediary.
        // Include transfer time so waiting for a response body adds no freshness.
        let initial_age =
            corrected_initial_age(&headers, SystemTime::now(), request_started.elapsed());
        Ok(JwkSetFetch {
            jwks: serde_json::from_slice(&jwks)?,
            cache_policy: Some(policy),
            initial_age,
            restrictions,
        })
    }

    async fn fetch_jwks_request_with_fallback(
        &self,
        uri: Uri,
        from_cache: bool,
    ) -> Result<(salvo_core::hyper::Response<salvo_core::hyper::body::Incoming>, Instant), JwtAuthError>
    {
        let (res, started) = self.fetch_jwks_response(uri.clone()).await?;
        if from_cache && matches!(res.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
            let refreshed = self.discover_jwks_uri().await?;
            if refreshed != uri {
                return self.fetch_jwks_response(refreshed).await;
            }
        }
        Ok((res, started))
    }

    /// Triggers an immediate update from the JWKS URL
    /// Pre-decodes JWK cryptographic material outside the write lock, then publishes
    /// response age, restrictions, and key material atomically under one write lock.
    async fn update_cache(&self) -> Result<UpdateAction, JwtAuthError> {
        let fetch = self.get_jwks().await;
        match fetch {
            Ok(fetch) => {
                let predecoded = if fetch.restrictions.no_store {
                    Some(std::collections::HashMap::new())
                } else {
                    let (needs_decode, validation, allow_symmetric) = {
                        let read = self.cache.read().await;
                        let (validation, allow_symmetric) = read.validation_policy();
                        (read.jwks != fetch.jwks, validation, allow_symmetric)
                    };
                    needs_decode.then(|| {
                        JwkSetStore::build_decoding_map(&fetch.jwks, &validation, allow_symmetric)
                    })
                };
                let mut write = self.cache.write().await;
                self.cache_state.set_response_age(fetch.initial_age);
                self.cache_state.set_is_error(false);
                let action = write.apply_prepared_fetch(fetch, predecoded);
                if matches!(
                    action,
                    UpdateAction::JwksUpdate | UpdateAction::JwksAndCacheUpdate(_)
                ) {
                    self.cache_state.clear_negative_kids();
                }
                Ok(action)
            }
            Err(e) => {
                self.cache_state.set_is_error(true);
                Err(e)
            }
        }
    }
    /// Triggers an eventual update from the JWKS URL
    /// Will only ever spawn one task at a single time.
    /// If called while an update task is currently running, will do nothing.
    fn revalidate_cache(&self) {
        if self
            .cache_state
            .begin_revalidation_after(self.revalidation_interval)
        {
            tracing::info!("Spawning Task to re-validate JWKS");
            let decoder = self.clone();
            tokio::task::spawn(async move {
                let _ = decoder.update_cache().await;
                decoder.cache_state.finish_revalidation();
                decoder.notifier.notify_waiters();
            });
        }
    }

    /// If the JWKS is currently updating in the background, this function resolves when the update
    /// is complete. If we are not currently updating the JWKS in the background, this function will
    /// resolve immediately.
    async fn wait_update(&self) {
        loop {
            let notified = self.notifier.notified();
            if !self.cache_state.is_revalidating() {
                break;
            }
            notified.await;
        }
    }

    /// Primary method for getting the [`DecodingInfo`] for a JWK needed to validate a JWT.
    /// If the kid was not present in [`JwkSetStore`]
    #[allow(clippy::future_not_send)]
    async fn get_kid_retry(&self, kid: impl AsRef<str>) -> Result<Arc<DecodingInfo>, JwtAuthError> {
        let kid = kid.as_ref();
        let requires_validation = {
            let read = self.cache.read().await;
            read.restrictions.revalidate || read.restrictions.no_store
        };
        if requires_validation {
            return self.revalidate_for_use(kid, false).await;
        }
        // Distinguish a missing kid in a still-usable cache from an expired cache:
        // unauthenticated unknown-kid probes use a dedicated miss cooldown so they
        // cannot starve scheduled refreshes when the cache's max-age expires.
        match self.get_kid(kid).await {
            Ok(Some(key)) => Ok(key),
            lookup => {
                let is_miss = matches!(lookup, Ok(None));
                if is_miss
                    && !self.revalidation_interval.is_zero()
                    && self.cache_state.is_negative_kid(kid, Instant::now())
                {
                    return Err(JwtAuthError::CacheError);
                }
                // The initiating lookup owns this refresh, so it can use a validated
                // transient key even if the response switches to no-cache/no-store.
                match self.revalidate_for_use(kid, is_miss).await {
                    Ok(key) => Ok(key),
                    Err(error) => {
                        // Another lookup may own the shared refresh. Cacheable
                        // responses can be reused by waiters; per-use responses cannot.
                        self.wait_update().await;
                        self.get_kid(kid).await.ok().flatten().ok_or(error)
                    }
                }
            }
        }
    }

    async fn revalidate_for_use(
        &self,
        kid: &str,
        is_miss: bool,
    ) -> Result<Arc<DecodingInfo>, JwtAuthError> {
        let claimed = if is_miss {
            self.cache_state
                .begin_miss_revalidation_after(self.revalidation_interval)
        } else {
            self.cache_state
                .begin_revalidation_after(self.revalidation_interval)
        };
        if !claimed {
            return Err(JwtAuthError::CacheError);
        }
        // A cancelled validation must release the claim, too.
        struct Claim<'a> {
            state: &'a CacheState,
            notifier: &'a Notify,
            is_miss: bool,
        }
        impl Drop for Claim<'_> {
            fn drop(&mut self) {
                if self.is_miss {
                    self.state.finish_miss_revalidation();
                } else {
                    self.state.finish_revalidation();
                }
                self.notifier.notify_waiters();
            }
        }
        let _claim = Claim {
            state: &self.cache_state,
            notifier: &self.notifier,
            is_miss,
        };
        let fetch = match self.get_jwks().await {
            Ok(fetch) => fetch,
            Err(error) => {
                self.cache_state.set_is_error(true);
                return Err(error);
            }
        };
        let (fallback_policy, needs_decode, validation, allow_symmetric) = {
            let read = self.cache.read().await;
            let (validation, allow_symmetric) = read.validation_policy();
            (
                read.cache_policy,
                !fetch.restrictions.no_store && read.jwks != fetch.jwks,
                validation,
                allow_symmetric,
            )
        };
        let effective_max_age = fetch.cache_policy.unwrap_or(fallback_policy).max_age;
        let initial_age = fetch.initial_age;
        let per_use = fetch.restrictions.revalidate
            || fetch.restrictions.no_store
            || effective_max_age.is_zero();
        let key = per_use
            .then(|| {
                JwkSetStore::decode_transient_key(&fetch.jwks, kid, &validation, allow_symmetric)
            })
            .flatten();
        let predecoded = if fetch.restrictions.no_store {
            Some(std::collections::HashMap::new())
        } else {
            needs_decode.then(|| {
                JwkSetStore::build_decoding_map(&fetch.jwks, &validation, allow_symmetric)
            })
        };

        let mut cache = self.cache.write().await;
        self.cache_state.set_response_age(initial_age);
        self.cache_state.set_is_error(false);
        let action = cache.apply_prepared_fetch(fetch, predecoded);
        if matches!(
            action,
            UpdateAction::JwksUpdate | UpdateAction::JwksAndCacheUpdate(_)
        ) {
            self.cache_state.clear_negative_kids();
        }
        drop(cache);
        if per_use {
            key.ok_or(JwtAuthError::CacheError)
        } else {
            // A cacheable response must still satisfy its corrected age window.
            if let Some(key) = self.get_kid(kid).await? {
                Ok(key)
            } else {
                if !self.revalidation_interval.is_zero() {
                    let neg_ttl = effective_max_age
                        .saturating_sub(initial_age)
                        .min(OIDC_NEGATIVE_KID_MAX_TTL);
                    self.cache_state
                        .record_negative_kid(kid, neg_ttl, Instant::now());
                }
                Err(JwtAuthError::CacheError)
            }
        }
    }

    /// Gets the decoding components of a JWK by kid from the JWKS in our cache.
    /// Refuses reuse outside the fresh/stale allowances or when per-use validation
    /// is required. Within an allowed stale window, also starts background refresh.
    #[allow(clippy::future_not_send)]
    async fn get_kid(&self, kid: &str) -> Result<Option<Arc<DecodingInfo>>, JwtAuthError> {
        let read_cache = self.cache.read().await;
        if read_cache.restrictions.revalidate || read_cache.restrictions.no_store {
            return Err(JwtAuthError::CacheError);
        }
        let age = self.cache_state.age();
        let max_age = read_cache.cache_policy.max_age;
        let cached_key = read_cache.get_key(kid);

        if age < max_age {
            return Ok(cached_key);
        }

        // If the stale while revalidate setting is present
        if let Some(swr) = read_cache.cache_policy.stale_while_revalidate {
            // if we're within the SWR allowed window
            if age < max_age.saturating_add(swr) {
                self.revalidate_cache();
                return Ok(cached_key);
            }
        }
        if let Some(swr_err) = read_cache.cache_policy.stale_if_error {
            // if the last update failed and the stale-if-error is present
            if age < max_age.saturating_add(swr_err) && self.cache_state.is_error() {
                self.revalidate_cache();
                return Ok(cached_key);
            }
        }
        drop(read_cache);
        tracing::debug!(?age, ?max_age, "JWKS cache is outside its reuse window");
        Err(JwtAuthError::CacheError)
    }
}

fn default_oidc_validation() -> Validation {
    // Preserve JWK-selected algorithms for the default OIDC builder instead of
    // jsonwebtoken's HS256-only default. An explicitly supplied Validation keeps
    // its own (possibly empty) allowlist.
    Validation {
        validate_nbf: true,
        algorithms: vec![
            Algorithm::HS256,
            Algorithm::HS384,
            Algorithm::HS512,
            Algorithm::ES256,
            Algorithm::ES384,
            Algorithm::RS256,
            Algorithm::RS384,
            Algorithm::RS512,
            Algorithm::PS256,
            Algorithm::PS384,
            Algorithm::PS512,
            Algorithm::EdDSA,
        ],
        ..Validation::default()
    }
}

fn configure_oidc_validation(
    mut validation: Validation,
    issuer: &str,
    audiences: Option<Vec<String>>,
) -> Result<Validation, JwtAuthError> {
    if validation.iss.is_none() {
        validation.set_issuer(&[issuer]);
    }
    validation.required_spec_claims.insert("iss".to_owned());

    if let Some(audiences) = audiences {
        if audiences.is_empty() {
            return Err(JwtAuthError::MissingOidcAudience);
        }
        validation.set_audience(&audiences);
        validation.validate_aud = true;
    }
    if validation.validate_aud {
        if validation.aud.is_none() {
            return Err(JwtAuthError::MissingOidcAudience);
        }
        validation.required_spec_claims.insert("aud".to_owned());
    }

    Ok(validation)
}

/// Struct used to store the computed information needed to decode a JWT
/// Intended to be cached inside of [`JwkSetStore`] to prevent decoding information about the same JWK more than once
pub struct DecodingInfo {
    // jwk: Jwk,
    key: DecodingKey,
    validation: Validation,
    // alg: Algorithm,
}
impl Debug for DecodingInfo {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodingInfo")
            .field("validation", &self.validation)
            .finish()
    }
}
impl DecodingInfo {
    fn new(key: DecodingKey, alg: Option<Algorithm>, validation_settings: &Validation) -> Self {
        let mut validation = validation_settings.clone();
        // An explicit JWK algorithm further restricts the caller's allowlist.
        // RFC 7517 section 4.4 makes `alg` optional, not a reason to add algorithms.
        validation.algorithms.retain(|allowed| alg.is_none_or(|alg| *allowed == alg));

        Self {
            // jwk,
            key,
            validation,
            // alg,
        }
    }

    fn decode<T>(&self, token: &str) -> Result<TokenData<T>, JwtAuthError>
    where
        T: for<'de> serde::de::Deserialize<'de> + Clone,
    {
        match jsonwebtoken::decode::<T>(token, &self.key, &self.validation) {
            Ok(data) => Ok(data),
            Err(e) => {
                tracing::error!(error = ?e, "error decoding jwt token");
                Err(JwtAuthError::from(e))
            }
        }
    }
}

/// Helper Struct that contains the response of a request to the jwks uri
/// `cache_policy` will be Some when [`cache::Strategy`] is set to [`cache::Strategy::Automatic`].
#[derive(Debug)]
pub(crate) struct JwkSetFetch {
    jwks: JwkSet,
    cache_policy: Option<CachePolicy>,
    initial_age: Duration,
    restrictions: CacheRestrictions,
}

#[derive(Debug, Deserialize)]
struct OidcConfig {
    issuer: String,
    jwks_uri: String,
}

fn parse_validated_oidc_uri_with_policy(
    raw: &str,
    require_https: bool,
    reject_non_global_ips: bool,
) -> Result<Uri, JwtAuthError> {
    let uri = raw.parse::<Uri>()?;
    let Some(scheme) = uri.scheme() else {
        return Err(JwtAuthError::DiscoverError);
    };
    if scheme != &Scheme::HTTPS && scheme != &Scheme::HTTP {
        return Err(JwtAuthError::DiscoverError);
    }
    if require_https && scheme != &Scheme::HTTPS {
        return Err(JwtAuthError::DiscoverError);
    }
    let Some(authority) = uri.authority() else {
        return Err(JwtAuthError::DiscoverError);
    };
    if authority.as_str().contains('@') {
        return Err(JwtAuthError::DiscoverError);
    }
    if reject_non_global_ips && let Some(host) = uri.host() {
        let bare = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        if bare.contains('%') {
            return Err(JwtAuthError::DisallowedOidcAddress(host.to_owned()));
        }
        if let Ok(ip) = bare.parse::<IpAddr>()
            && !is_globally_routable_ip(ip)
        {
            return Err(JwtAuthError::DisallowedOidcAddress(ip.to_string()));
        }
        let ascii_host = bare.trim_end_matches('.');
        if ascii_host.eq_ignore_ascii_case("localhost")
            || ascii_host
                .to_ascii_lowercase()
                .ends_with(".localhost")
        {
            return Err(JwtAuthError::DisallowedOidcAddress(host.to_owned()));
        }
    }
    Ok(uri)
}

#[cfg(test)]
fn validate_discovered_jwks_uri(issuer: &str, jwks_uri: &str) -> Result<Uri, JwtAuthError> {
    validate_discovered_jwks_uri_with_policy(issuer, jwks_uri, false)
}

fn validate_discovered_jwks_uri_with_policy(
    issuer: &str,
    jwks_uri: &str,
    reject_non_global_ips: bool,
) -> Result<Uri, JwtAuthError> {
    let issuer_uri =
        parse_validated_oidc_uri_with_policy(issuer, reject_non_global_ips, reject_non_global_ips)?;
    let require_https = reject_non_global_ips || issuer_uri.scheme() == Some(&Scheme::HTTPS);
    parse_validated_oidc_uri_with_policy(jwks_uri, require_https, reject_non_global_ips)
}

async fn collect_limited_body(
    body: salvo_core::hyper::body::Incoming,
    max_size: usize,
) -> Result<Bytes, JwtAuthError> {
    let limited = Limited::new(body, max_size);
    let collected = timeout(OIDC_HTTP_TIMEOUT, limited.collect())
        .await
        .map_err(|_| JwtAuthError::OidcHttpTimeout)?
        .map_err(|error| {
            if error.is::<http_body_util::LengthLimitError>() {
                JwtAuthError::OidcResponseTooLarge(max_size)
            } else {
                JwtAuthError::OidcBodyRead(error)
            }
        })?;
    Ok(collected.to_bytes())
}

pub(crate) fn decode_jwk(
    jwk: &Jwk,
    validation: &Validation,
    allow_symmetric_jwks: bool,
) -> Result<(String, DecodingInfo), JwtAuthError> {
    if jwk
        .common
        .public_key_use
        .as_ref()
        .is_some_and(|usage| *usage != PublicKeyUse::Signature)
        || jwk.common.key_operations.as_ref().is_some_and(|operations| {
            !operations.contains(&KeyOperations::Verify)
                || operations
                    .iter()
                    .any(|operation| !matches!(operation, KeyOperations::Sign | KeyOperations::Verify))
        })
    {
        return Err(JwtAuthError::InvalidJwk);
    }
    let kid = jwk.common.key_id.clone();
    let alg = jwk.common.key_algorithm
        .map(|alg| Algorithm::from_str(alg.to_string().as_str()))
        .transpose()?;
    let mut validation = validation.clone();
    validation.algorithms.retain(|algorithm| match (&jwk.algorithm, algorithm) {
        (AlgorithmParameters::RSA(_), Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512
            | Algorithm::PS256 | Algorithm::PS384 | Algorithm::PS512) => true,
        (AlgorithmParameters::EllipticCurve(params), Algorithm::ES256) => params.curve == EllipticCurve::P256,
        (AlgorithmParameters::EllipticCurve(params), Algorithm::ES384) => params.curve == EllipticCurve::P384,
        (AlgorithmParameters::OctetKey(_), Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512) => true,
        (AlgorithmParameters::OctetKeyPair(params), Algorithm::EdDSA) => params.curve == EllipticCurve::Ed25519,
        _ => false,
    });

    let dec_key = match jwk.algorithm {
        jsonwebtoken::jwk::AlgorithmParameters::EllipticCurve(ref params) => {
            let x_cmp = b64_decode(&params.x)?;
            let y_cmp = b64_decode(&params.y)?;
            let mut public_key = Vec::with_capacity(1 + params.x.len() + params.y.len());
            public_key.push(0x04);
            public_key.extend_from_slice(&x_cmp);
            public_key.extend_from_slice(&y_cmp);
            Some(DecodingKey::from_ec_der(&public_key))
        }
        jsonwebtoken::jwk::AlgorithmParameters::RSA(ref params) => {
            DecodingKey::from_rsa_components(&params.n, &params.e).ok()
        }
        jsonwebtoken::jwk::AlgorithmParameters::OctetKey(ref params) => {
            if !allow_symmetric_jwks {
                tracing::warn!(
                    kid = ?kid,
                    "rejecting symmetric (oct) JWK; OIDC JWKS should publish public keys. \
                     Enable allow_symmetric_jwks(true) on the decoder builder to opt in."
                );
                return Err(JwtAuthError::InvalidJwk);
            }
            // RFC 7518 section 6.4.1 encodes `k` as unpadded base64url.
            // from_base64_secret instead expects standard, padded base64.
            DecodingKey::from_secret(&b64_decode(&params.value)?).ok()
        }
        jsonwebtoken::jwk::AlgorithmParameters::OctetKeyPair(ref params) => {
            let der = b64_decode(&params.x)?;

            Some(DecodingKey::from_ed_der(&der))
        }
        _ => None,
    };
    match (kid, dec_key) {
        (Some(kid), Some(dec_key)) => {
            let info = DecodingInfo::new(dec_key, alg, &validation);
            Ok((kid, info))
        }
        _ => Err(JwtAuthError::InvalidJwk),
    }
}

fn b64_decode<T: AsRef<[u8]>>(input: T) -> Result<Vec<u8>, base64::DecodeError> {
    URL_SAFE_NO_PAD.decode(input.as_ref())
}

fn corrected_initial_age(
    headers: &HeaderMap,
    received: SystemTime,
    transfer: Duration,
) -> Duration {
    let apparent = headers
        .typed_get::<Date>()
        .and_then(|date| received.duration_since(SystemTime::from(date)).ok())
        .unwrap_or_default();
    apparent.max(Duration::from_secs(response_age(headers.get(AGE))).saturating_add(transfer))
}

fn response_age(value: Option<&HeaderValue>) -> u64 {
    // Age is a non-negative integer. Use only the first list member if an
    // intermediary combined duplicate fields (RFC 9111 section 5.1).
    let Some(value) = value.and_then(|value| value.as_bytes().split(|byte| *byte == b',').next())
    else {
        return 0;
    };
    let value = value.trim_ascii();
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return 0;
    }
    // An overflowing age means very old, rather than an apparently fresh zero.
    value.iter().fold(0u64, |age, byte| {
        age.saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'))
    })
}

pub(crate) fn current_time() -> u64 {
    // Called on the token-validation hot path; treat a clock set before the epoch
    // (NTP step / VM time travel) as `0` rather than panicking.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hyper_util::rt::TokioIo;
    use salvo_core::hyper::{Response, server::conn::http1, service::service_fn};
    use serde_json::json;

    use super::*;

    #[test]
    fn symmetric_jwk_uses_unpadded_base64url_key_material() {
        let _ = crate::install_crypto_provider();
        for (algorithm, secret) in [
            (Algorithm::HS256, vec![1; 32]),
            (Algorithm::HS384, vec![1; 48]),
            (Algorithm::HS512, vec![1; 64]),
            (Algorithm::HS256, vec![251; 33]),
            (Algorithm::HS256, vec![255; 33]),
        ] {
            let jwk: Jwk = serde_json::from_value(json!({
                "kty": "oct", "kid": "local-test", "alg": algorithm,
                "k": URL_SAFE_NO_PAD.encode(&secret),
            })).unwrap();
            let token = jsonwebtoken::encode(
                &jsonwebtoken::Header::new(algorithm),
                &json!({"sub": "local-user", "exp": current_time() + 300}),
                &jsonwebtoken::EncodingKey::from_secret(&secret).unwrap(),
            ).unwrap();
            let validation = Validation::new(algorithm);
            assert!(matches!(decode_jwk(&jwk, &validation, false), Err(JwtAuthError::InvalidJwk)));
            let (_, info) = decode_jwk(&jwk, &validation, true)
                .expect("a standards-compliant symmetric JWK must be accepted when enabled");
            assert_eq!(info.decode::<serde_json::Value>(&token).unwrap().claims["sub"], "local-user");
        }
    }

    #[test]
    fn symmetric_jwk_rejects_non_base64url_key_material() {
        for key in ["", "A", "AA==", "AA+A", "AA/A", "not base64url"] {
            let jwk: Jwk = serde_json::from_value(json!({
                "kty": "oct", "kid": "local-test", "alg": "HS256", "k": key,
            })).unwrap();
            assert!(decode_jwk(&jwk, &Validation::new(Algorithm::HS256), true).is_err());
        }
    }

    pub(super) fn test_http_client() -> HyperClient {
        let tls = rustls::ClientConfig::builder_with_provider(default_rustls_crypto_provider())
            .with_safe_default_protocol_versions().unwrap()
            .with_root_certificates(rustls::RootCertStore::empty()).with_no_client_auth();
        let connector = HttpsConnectorBuilder::new().with_tls_config(tls)
            .https_or_http().enable_http1().build();
        Client::builder(TokioExecutor::new()).build(connector)
    }

    #[test]
    fn response_age_uses_first_delta_seconds_and_saturates_overflow() {
        assert_eq!(response_age(None), 0);
        for (value, expected) in [
            ("0", 0), ("3600", 3600), (" 3599 \t", 3599), ("12, 999", 12),
            ("+12", 0), ("-12", 0), ("1.2", 0), ("unknown", 0), ("", 0),
            ("18446744073709551615", u64::MAX),
            ("18446744073709551616", u64::MAX),
            ("99999999999999999999999999999999", u64::MAX),
        ] {
            assert_eq!(response_age(Some(&HeaderValue::from_str(value).unwrap())), expected, "{value}");
        }
    }

    #[tokio::test]
    async fn later_cache_control_field_limits_failed_refresh_fallback() {
        let _ = crate::install_crypto_provider();
        // The positive case ensures a refresh failure can still use an explicitly
        // permitted stale key. Only the policy in the second field differs.
        for (stale_if_error, allow_stale) in [(0, false), (60, true)] {
            timeout(Duration::from_secs(5), async {
                struct ServerTask(tokio::task::JoinHandle<()>);
                impl Drop for ServerTask {
                    fn drop(&mut self) {
                        self.0.abort();
                    }
                }

                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let issuer = format!("http://{}", listener.local_addr().unwrap());
                let discovery = json!({"issuer":issuer,"jwks_uri":format!("{issuer}/jwks")}).to_string();
                let unavailable = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let fetches = Arc::new(AtomicUsize::new(0));
                let (server_unavailable, server_fetches) = (unavailable.clone(), fetches.clone());
                let _server = ServerTask(tokio::spawn(async move {
                    loop {
                        let (stream, _) = listener.accept().await.unwrap();
                        let (unavailable, fetches, discovery) = (
                            server_unavailable.clone(), server_fetches.clone(), discovery.clone(),
                        );
                        tokio::spawn(async move {
                            let service = service_fn(move |req: salvo_core::hyper::Request<_>| {
                                let jwks = req.uri().path() == "/jwks";
                                let failed = jwks && unavailable.load(Ordering::SeqCst);
                                let body = if jwks {
                                    fetches.fetch_add(1, Ordering::SeqCst);
                                    json!({"keys":[{"kty":"oct","kid":"cached","alg":"HS256","k":"c2VjcmV0"}]}).to_string()
                                } else {
                                    discovery.clone()
                                };
                                async move {
                                    Ok::<_, Infallible>(Response::builder()
                                        .status(if failed { 503 } else { 200 })
                                        .header(CACHE_CONTROL, "max-age=1, stale-while-revalidate=0")
                                        .header(CACHE_CONTROL, format!("stale-if-error={stale_if_error}"))
                                        .body(Full::new(Bytes::from(body))).unwrap())
                                }
                            });
                            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                        });
                    }
                }));

                let decoder = OidcDecoder::builder(issuer)
                    .audience("test-client")
                    .allow_symmetric_jwks(true)
                    .allow_non_global_ips(true)
                    .http_client(test_http_client())
                    .build().await.unwrap();
                assert!(decoder.get_kid_retry("cached").await.is_ok());
                assert_eq!(fetches.load(Ordering::SeqCst), 1);

                unavailable.store(true, Ordering::SeqCst);
                // Expire the cache without waiting for wall-clock boundaries.
                decoder.cache_state.set_last_update(current_time() - 3);
                let result = decoder.get_kid_retry("cached").await;
                assert_eq!(result.is_ok(), allow_stale, "stale-if-error={stale_if_error}");
                assert!(decoder.cache_state.is_error());
                assert_eq!(fetches.load(Ordering::SeqCst), 2);
                assert!(decoder.cache.read().await.get_key("cached").is_some());
            }).await.expect("local JWKS fallback test timed out");
        }
    }

    #[tokio::test]
    async fn quoted_cache_extensions_do_not_delay_jwks_key_revocation() {
        let _ = crate::install_crypto_provider();
        struct ServerTask(tokio::task::JoinHandle<()>);
        impl Drop for ServerTask {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let discovery = json!({"issuer":issuer,"jwks_uri":format!("{issuer}/jwks")}).to_string();
        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fetches = Arc::new(AtomicUsize::new(0));
        let (server_revoked, server_fetches) = (revoked.clone(), fetches.clone());
        let _server = ServerTask(tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (revoked, fetches, discovery) = (
                    server_revoked.clone(),
                    server_fetches.clone(),
                    discovery.clone(),
                );
                tokio::spawn(async move {
                    let service = service_fn(move |req: salvo_core::hyper::Request<_>| {
                        let body = if req.uri().path() == "/jwks" {
                            fetches.fetch_add(1, Ordering::SeqCst);
                            if revoked.load(Ordering::SeqCst) {
                                json!({"keys":[]})
                            } else {
                                json!({"keys":[{"kty":"oct","kid":"initial","alg":"HS256","k":"c2VjcmV0"}]})
                            }.to_string()
                        } else {
                            discovery.clone()
                        };
                        async move {
                            Ok::<_, Infallible>(Response::builder()
                                .header(CACHE_CONTROL, "max-age=1, stale-while-revalidate=0, extension=\"ignored,max-age=2592000,ignored\"")
                                .body(Full::new(Bytes::from(body))).unwrap())
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        }));

        let mut header = jsonwebtoken::Header::new(Algorithm::HS256);
        header.kid = Some("initial".into());
        let token = jsonwebtoken::encode(
            &header,
            &json!({"iss":issuer,"aud":"test-client","exp":current_time()+3600}),
            &jsonwebtoken::EncodingKey::from_secret(b"secret").unwrap(),
        )
        .unwrap();
        for expire_initial_cache in [false, true] {
            revoked.store(false, Ordering::SeqCst);
            let decoder = OidcDecoder::builder(issuer.clone())
                .audience("test-client")
                .allow_symmetric_jwks(true)
                .allow_non_global_ips(true)
                .http_client(test_http_client())
                .build()
                .await
                .unwrap()
                // Freshness is tested independently of the refresh cooldown.
                .revalidation_interval(Duration::ZERO);
            if expire_initial_cache {
                decoder
                    .cache_state
                    .set_last_update(current_time().saturating_sub(3));
            }
            assert!(
                decoder
                    .decode::<serde_json::Value>(&token, &mut Depot::new())
                    .await
                    .is_ok()
            );
            // A slow runner may legitimately refresh the one-second cache during
            // the initial decode. Count subsequent requests from that point.
            let initial_fetches = fetches.load(Ordering::SeqCst);
            revoked.store(true, Ordering::SeqCst);
            // Expire the trusted one-second policy without depending on scheduling.
            // Three seconds must not expire the quoted extension's bogus month.
            decoder
                .cache_state
                .set_last_update(current_time().saturating_sub(3));
            assert!(
                decoder
                    .decode::<serde_json::Value>(&token, &mut Depot::new())
                    .await
                    .is_err(),
                "revoked key remained usable after the endpoint's max-age"
            );
            assert_eq!(fetches.load(Ordering::SeqCst), initial_fetches + 1);
        }
    }

    #[tokio::test]
    async fn discovery_issuer_is_required_and_must_match_before_fetching_jwks() {
        for mode in ["mismatch", "missing", "missing-slash", "extra-slash", "match", "tenant"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let configured = match mode {
                "missing-slash" => format!("{base}/"),
                "tenant" => format!("{base}/tenant/"),
                _ => base.clone(),
            };
            let mut metadata = json!({"jwks_uri": format!("{base}/jwks")});
            if mode != "missing" {
                metadata["issuer"] = json!(match mode {
                    "mismatch" => format!("{base}/other-tenant"),
                    "missing-slash" => base.clone(),
                    "extra-slash" => format!("{base}/"),
                    _ => configured.clone(),
                });
            }
            let metadata = metadata.to_string();
            let fetches = Arc::new(AtomicUsize::new(0));
            let server_fetches = Arc::clone(&fetches);
            let server = tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let metadata = metadata.clone();
                    let fetches = Arc::clone(&server_fetches);
                    tokio::spawn(async move {
                        let service = service_fn(move |req: salvo_core::hyper::Request<_>| {
                            let body = if req.uri().path() == "/jwks" {
                                fetches.fetch_add(1, Ordering::Relaxed);
                                r#"{"keys":[]}"#.to_owned()
                            } else { metadata.clone() };
                            async move { Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(body)))) }
                        });
                        let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                    });
                }
            });
            let result = OidcDecoder::builder(&configured).audience("test-client")
                .allow_non_global_ips(true)
                .http_client(test_http_client()).build().await;
            server.abort();
            let expected = matches!(mode, "match" | "tenant");
            assert_eq!(result.is_ok(), expected, "discovery mode {mode}");
            assert_eq!(fetches.load(Ordering::Relaxed), usize::from(expected), "discovery mode {mode}");
        }
    }

    #[test]
    fn jwk_rejects_explicit_non_verification_purposes() {
        for usage in [
            json!({"use":"enc"}), json!({"use":"unknown"}),
            json!({"key_ops":[]}), json!({"key_ops":["encrypt"]}),
            json!({"key_ops":["sign"]}), json!({"key_ops":["verify", "encrypt"]}),
            json!({"use":"enc", "key_ops":["verify"]}),
            json!({"use":"sig", "key_ops":["encrypt"]}),
        ] {
            let mut key = json!({"kty":"oct", "kid":"test", "alg":"HS256", "k":"c2VjcmV0"});
            key.as_object_mut().unwrap().extend(usage.as_object().unwrap().clone());
            let jwk: Jwk = serde_json::from_value(key).unwrap();
            assert!(matches!(decode_jwk(&jwk, &Validation::new(Algorithm::HS256), true), Err(JwtAuthError::InvalidJwk)), "purpose {usage}");
        }
    }

    #[test]
    fn jwk_accepts_missing_or_consistent_verification_purposes() {
        let _ = crate::install_crypto_provider();
        let token = jsonwebtoken::encode(&jsonwebtoken::Header::new(Algorithm::HS256),
            &json!({"exp": current_time() + 3600}), &jsonwebtoken::EncodingKey::from_secret(b"secret").unwrap()).unwrap();
        for usage in [json!({}), json!({"use":"sig"}), json!({"key_ops":["verify"]}),
            json!({"key_ops":["sign", "verify"]}), json!({"use":"sig", "key_ops":["verify"]})] {
            let mut key = json!({"kty":"oct", "kid":"test", "alg":"HS256", "k":"c2VjcmV0"});
            key.as_object_mut().unwrap().extend(usage.as_object().unwrap().clone());
            let jwk: Jwk = serde_json::from_value(key).unwrap();
            let (_, info) = decode_jwk(&jwk, &Validation::new(Algorithm::HS256), true).unwrap();
            assert!(info.decode::<serde_json::Value>(&token).is_ok(), "purpose {usage}");
        }
    }

    #[test]
    fn refreshed_jwks_excludes_encryption_keys_and_removes_revoked_purposes() {
        let mut store = JwkSetStore::new(JwkSet { keys: vec![] }, CachePolicy::default(), Validation::new(Algorithm::HS256))
            .with_allow_symmetric_jwks(true);
        let mut signing = json!({"kty":"oct", "kid":"signing", "alg":"HS256", "k":"c2VjcmV0", "use":"sig", "key_ops":["verify"]});
        let encryption = json!({"kty":"oct", "kid":"encryption", "alg":"HS256", "k":"c2VjcmV0", "use":"enc", "key_ops":["encrypt"]});
        store.update_fetch(JwkSetFetch { jwks: serde_json::from_value(json!({"keys":[&signing, encryption]})).unwrap(),
            cache_policy: Some(CachePolicy::default()), initial_age: Duration::ZERO, restrictions: CacheRestrictions::default() });
        assert!(store.get_key("signing").is_some());
        assert!(store.get_key("encryption").is_none());
        signing["use"] = json!("enc");
        signing["key_ops"] = json!(["encrypt"]);
        store.update_fetch(JwkSetFetch { jwks: serde_json::from_value(json!({"keys":[signing]})).unwrap(),
            cache_policy: Some(CachePolicy::default()), initial_age: Duration::ZERO, restrictions: CacheRestrictions::default() });
        assert!(store.get_key("signing").is_none());
    }

    #[test]
    fn explicit_algorithm_policy_rejects_an_otherwise_valid_signature() {
        let _ = crate::install_crypto_provider();
        let secret = b"test-only-secret";
        let claims = json!({"exp": current_time() + 3600});
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(Algorithm::HS512),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(secret).unwrap(),
        )
        .unwrap();

        let denied = DecodingInfo::new(
            DecodingKey::from_secret(secret).unwrap(),
            Some(Algorithm::HS512),
            &Validation::new(Algorithm::HS256),
        );
        assert!(denied.decode::<serde_json::Value>(&token).is_err());

        let allowed = DecodingInfo::new(
            DecodingKey::from_secret(secret).unwrap(),
            Some(Algorithm::HS512),
            &Validation::new(Algorithm::HS512),
        );
        assert!(allowed.decode::<serde_json::Value>(&token).is_ok());

        let default = DecodingInfo::new(
            DecodingKey::from_secret(secret).unwrap(),
            Some(Algorithm::HS512),
            &default_oidc_validation(),
        );
        assert!(default.decode::<serde_json::Value>(&token).is_ok());

        let mut validation = Validation::new(Algorithm::HS512);
        validation.algorithms.clear();
        let info = DecodingInfo::new(
            DecodingKey::from_secret(secret).unwrap(),
            Some(Algorithm::HS512),
            &validation,
        );
        assert!(info.decode::<serde_json::Value>(&token).is_err());
    }

    #[tokio::test]
    async fn unknown_kids_share_a_cooldown_and_rotation_remains_possible() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let discovery = format!(r#"{{"issuer":"{issuer}","jwks_uri":"{issuer}/jwks"}}"#);
        let keys = Arc::new(std::sync::RwLock::new(
            json!({"keys": [{
                "kty": "oct", "kid": "initial", "alg": "HS256", "k": "c2VjcmV0"
            }]})
            .to_string(),
        ));
        let requests = Arc::new(AtomicUsize::new(0));
        let server_keys = Arc::clone(&keys);
        let server_requests = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let keys = Arc::clone(&server_keys);
                let requests = Arc::clone(&server_requests);
                let discovery = discovery.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: salvo_core::hyper::Request<_>| {
                        let body = if req.uri().path() == "/jwks" {
                            requests.fetch_add(1, Ordering::Relaxed);
                            keys.read().unwrap().clone()
                        } else {
                            discovery.clone()
                        };
                        async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(if body.is_empty() {
                                        salvo_core::http::StatusCode::SERVICE_UNAVAILABLE
                                    } else {
                                        salvo_core::http::StatusCode::OK
                                    })
                                    .header(CACHE_CONTROL, "max-age=3600")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let tls = rustls::ClientConfig::builder_with_provider(default_rustls_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new()).build(connector);
        let decoder = OidcDecoder::builder(issuer)
            .audience("test-client")
            .allow_symmetric_jwks(true)
            .allow_non_global_ips(true)
            .http_client(client)
            .build()
            .await
            .unwrap();
        assert!(decoder.get_kid_retry("initial").await.is_ok());
        for kid in ["missing-a", "missing-b", "missing-c"] {
            assert!(decoder.get_kid_retry(kid).await.is_err());
        }
        // One initial fetch and one early refresh, regardless of the number of
        // distinct misses or clones of the decoder.
        assert!(decoder.clone().get_kid_retry("missing-d").await.is_err());
        assert_eq!(requests.load(Ordering::Relaxed), 2);

        *keys.write().unwrap() = json!({"keys": [{
            "kty": "oct", "kid": "rotated", "alg": "HS256", "k": "c2VjcmV0"
        }]})
        .to_string();
        tokio::time::sleep(OIDC_REVALIDATION_INTERVAL + Duration::from_millis(20)).await;
        assert!(decoder.get_kid_retry("rotated").await.is_ok());
        assert_eq!(requests.load(Ordering::Relaxed), 3);

        // Failed refreshes are rate-limited too, while already cached keys keep
        // working throughout their advertised freshness lifetime.
        keys.write().unwrap().clear();
        tokio::time::sleep(OIDC_REVALIDATION_INTERVAL + Duration::from_millis(20)).await;
        for kid in ["missing-e", "missing-f", "missing-g"] {
            assert!(decoder.get_kid_retry(kid).await.is_err());
        }
        assert_eq!(requests.load(Ordering::Relaxed), 4);
        assert!(decoder.get_kid_retry("rotated").await.is_ok());
        server.abort();
    }

    #[test]
    fn test_uses_provided_http_client_without_building_default_client() {
        let resolved =
            resolve_or_else(Some("provided-client"), || -> Result<&str, JwtAuthError> {
                panic!("default HTTP client should not be built when a custom client is supplied")
            })
            .unwrap();

        assert_eq!(resolved, "provided-client");
    }

    #[test]
    fn test_decode_jwk_invalid_rsa_components() {
        let jwk_json = json!({
            "kty": "RSA",
            "kid": "test-rsa",
            "n": "...",
            "e": "AQAB"
        });
        let jwk: Jwk = serde_json::from_value(jwk_json).unwrap();
        let validation = Validation::new(Algorithm::RS256);
        let result = decode_jwk(&jwk, &validation, false);
        assert!(result.is_err());
    }

    #[test]
    fn missing_jwk_algorithm_only_keeps_compatible_policy_algorithms() {
        let policy = default_oidc_validation();
        for (parameters, expected) in [
            (json!({"kty":"RSA", "n":"AQ", "e":"AQAB"}), vec![Algorithm::RS256, Algorithm::RS384, Algorithm::RS512, Algorithm::PS256, Algorithm::PS384, Algorithm::PS512]),
            (json!({"kty":"EC", "crv":"P-256", "x":"AQ", "y":"AQ"}), vec![Algorithm::ES256]),
            (json!({"kty":"EC", "crv":"P-384", "x":"AQ", "y":"AQ"}), vec![Algorithm::ES384]),
            (json!({"kty":"EC", "crv":"P-521", "x":"AQ", "y":"AQ"}), vec![]),
            (json!({"kty":"OKP", "crv":"Ed25519", "x":"AQ"}), vec![Algorithm::EdDSA]),
            (json!({"kty":"OKP", "crv":"P-256", "x":"AQ"}), vec![]),
            (json!({"kty":"oct", "k":"c2VjcmV0"}), vec![Algorithm::HS256, Algorithm::HS384, Algorithm::HS512]),
        ] {
            let mut parameters = parameters;
            parameters["kid"] = json!("test");
            let jwk: Jwk = serde_json::from_value(parameters).unwrap();
            let (_, info) = decode_jwk(&jwk, &policy, true).unwrap();
            assert_eq!(info.validation.algorithms, expected);

            let mut deny_all = policy.clone();
            deny_all.algorithms.clear();
            let (_, info) = decode_jwk(&jwk, &deny_all, true).unwrap();
            assert!(info.validation.algorithms.is_empty());
        }
    }

    #[test]
    fn test_decode_jwk_rejects_symmetric_by_default() {
        // valid base64url of "secret"
        let jwk_json = json!({
            "kty": "oct",
            "kid": "test-oct",
            "alg": "HS256",
            "k": "c2VjcmV0"
        });
        let jwk: Jwk = serde_json::from_value(jwk_json).unwrap();
        let validation = Validation::new(Algorithm::HS256);
        let result = decode_jwk(&jwk, &validation, false);
        assert!(matches!(result, Err(JwtAuthError::InvalidJwk)));
    }

    #[test]
    fn test_decode_jwk_accepts_symmetric_when_opted_in() {
        let jwk_json = json!({
            "kty": "oct",
            "kid": "test-oct",
            "alg": "HS256",
            "k": "c2VjcmV0"
        });
        let jwk: Jwk = serde_json::from_value(jwk_json).unwrap();
        let validation = Validation::new(Algorithm::HS256);
        let result = decode_jwk(&jwk, &validation, true);
        assert!(result.is_ok());
    }

    #[test]
    fn test_decode_jwk_rejects_unknown_key_type() {
        let jwk_json = json!({
            "kty": "unknown",
            "kid": "test-unknown",
            "alg": "RS256"
        });
        let jwk: Jwk = serde_json::from_value(jwk_json).unwrap();
        let validation = Validation::new(Algorithm::RS256);
        let result = decode_jwk(&jwk, &validation, false);
        assert!(matches!(result, Err(JwtAuthError::InvalidJwk)));
    }

    #[test]
    fn test_oidc_validation_requires_audience() {
        assert!(default_oidc_validation().validate_nbf);
        let result =
            configure_oidc_validation(Validation::default(), "https://issuer.example", None);

        assert!(matches!(result, Err(JwtAuthError::MissingOidcAudience)));
    }

    #[test]
    fn test_oidc_validation_sets_issuer_and_audience_claims() {
        let validation = configure_oidc_validation(
            Validation::default(),
            "https://issuer.example",
            Some(vec!["client-id".to_owned()]),
        )
        .unwrap();

        assert!(
            validation
                .iss
                .as_ref()
                .is_some_and(|iss| iss.contains("https://issuer.example"))
        );
        assert!(
            validation
                .aud
                .as_ref()
                .is_some_and(|aud| aud.contains("client-id"))
        );
        assert!(validation.required_spec_claims.contains("iss"));
        assert!(validation.required_spec_claims.contains("aud"));
    }

    #[test]
    fn test_oidc_validation_preserves_trailing_slash_issuer() {
        let validation = configure_oidc_validation(
            Validation::default(),
            "https://issuer.example/",
            Some(vec!["client-id".to_owned()]),
        )
        .unwrap();

        assert!(
            validation
                .iss
                .as_ref()
                .is_some_and(|iss| iss.contains("https://issuer.example/"))
        );
        assert!(
            validation
                .iss
                .as_ref()
                .is_some_and(|iss| !iss.contains("https://issuer.example"))
        );
    }

    #[test]
    fn transient_upstream_error_classification_distinguishes_token_errors() {
        assert!(JwtAuthError::OidcHttpTimeout.is_transient_upstream_error());
        assert!(
            JwtAuthError::OidcHttpStatus(StatusCode::SERVICE_UNAVAILABLE)
                .is_transient_upstream_error()
        );
        assert!(
            JwtAuthError::OidcHttpStatus(StatusCode::TOO_MANY_REQUESTS)
                .is_transient_upstream_error()
        );
        assert!(!JwtAuthError::OidcHttpStatus(StatusCode::NOT_FOUND).is_transient_upstream_error());
        assert!(!JwtAuthError::MissingKid.is_transient_upstream_error());
        assert!(!JwtAuthError::InvalidJwk.is_transient_upstream_error());
    }

    #[tokio::test]
    async fn discovery_uri_is_cached_and_rediscovered_on_404_jwks_rotation() {
        let _ = crate::install_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let jwks_path = Arc::new(std::sync::RwLock::new("/jwks-v1".to_owned()));
        let discovery_hits = Arc::new(AtomicUsize::new(0));
        let jwks_hits = Arc::new(AtomicUsize::new(0));
        let (srv_issuer, srv_path, srv_disc, srv_jwks) = (
            issuer.clone(),
            Arc::clone(&jwks_path),
            Arc::clone(&discovery_hits),
            Arc::clone(&jwks_hits),
        );
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (issuer, path, disc_hits, jwks_hits) = (
                    srv_issuer.clone(),
                    Arc::clone(&srv_path),
                    Arc::clone(&srv_disc),
                    Arc::clone(&srv_jwks),
                );
                tokio::spawn(async move {
                    let service = service_fn(move |req: salvo_core::hyper::Request<_>| {
                        let req_path = req.uri().path().to_owned();
                        let current_jwks_path = path.read().unwrap().clone();
                        let (status, body) = if req_path == "/.well-known/openid-configuration" {
                            disc_hits.fetch_add(1, Ordering::SeqCst);
                            (
                                StatusCode::OK,
                                json!({
                                    "issuer": issuer,
                                    "jwks_uri": format!("{issuer}{current_jwks_path}")
                                })
                                .to_string(),
                            )
                        } else if req_path == current_jwks_path {
                            jwks_hits.fetch_add(1, Ordering::SeqCst);
                            let kid = if req_path == "/jwks-v2" { "v2" } else { "v1" };
                            (
                                StatusCode::OK,
                                json!({"keys":[{"kty":"oct","kid":kid,"alg":"HS256","k":"c2VjcmV0"}]})
                                    .to_string(),
                            )
                        } else {
                            (StatusCode::NOT_FOUND, String::new())
                        };
                        async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CACHE_CONTROL, "max-age=1, must-revalidate")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let decoder = OidcDecoder::builder(&issuer)
            .audience("test-client")
            .allow_symmetric_jwks(true)
            .allow_non_global_ips(true)
            .http_client(test_http_client())
            .build()
            .await
            .unwrap()
            .revalidation_interval(Duration::ZERO);
        assert_eq!(discovery_hits.load(Ordering::SeqCst), 1);
        assert_eq!(jwks_hits.load(Ordering::SeqCst), 1);

        // Refreshing JWKS after cache expiry reuses the cached jwks_uri without re-hitting discovery.
        decoder.cache_state.set_response_age(Duration::from_secs(3));
        assert!(decoder.get_kid_retry("v1").await.is_ok());
        assert_eq!(discovery_hits.load(Ordering::SeqCst), 1);
        assert_eq!(jwks_hits.load(Ordering::SeqCst), 2);

        // When the IdP moves jwks_uri and returns 404 on the old endpoint, discovery refreshes automatically.
        *jwks_path.write().unwrap() = "/jwks-v2".to_owned();
        decoder.cache_state.set_response_age(Duration::from_secs(3));
        assert!(decoder.get_kid_retry("v2").await.is_ok());
        assert_eq!(discovery_hits.load(Ordering::SeqCst), 2);
        assert_eq!(jwks_hits.load(Ordering::SeqCst), 3);
        server.abort();
    }

    #[tokio::test]
    async fn unknown_kid_miss_cooldown_does_not_starve_expired_cache_refresh() {
        let _ = crate::install_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let discovery = json!({"issuer":issuer,"jwks_uri":format!("{issuer}/jwks")}).to_string();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let discovery = discovery.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: salvo_core::hyper::Request<_>| {
                        let body = if req.uri().path() == "/jwks" {
                            json!({"keys":[{"kty":"oct","kid":"valid","alg":"HS256","k":"c2VjcmV0"}]})
                                .to_string()
                        } else {
                            discovery.clone()
                        };
                        async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .header(CACHE_CONTROL, "max-age=60, must-revalidate")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let decoder = OidcDecoder::builder(&issuer)
            .audience("test-client")
            .allow_symmetric_jwks(true)
            .allow_non_global_ips(true)
            .http_client(test_http_client())
            .build()
            .await
            .unwrap()
            .revalidation_interval(Duration::from_secs(3600));

        // Unauthenticated unknown-kid probe consumes the miss refresh budget while cache is fresh.
        assert!(decoder.get_kid_retry("attacker-unknown-kid").await.is_err());

        // When the cache subsequently expires, legitimate revalidation still has its own budget.
        decoder
            .cache_state
            .set_response_age(Duration::from_secs(120));
        assert!(
            decoder.get_kid_retry("valid").await.is_ok(),
            "unknown-kid probes must not starve expired-cache revalidation"
        );
        server.abort();
    }

    #[tokio::test]
    async fn negative_kid_lru_absorbs_repeated_forged_kids_and_returns_503_on_upstream_outage() {
        use salvo_core::test::TestClient;
        use salvo_core::{Router, Service, handler};

        use crate::JwtAuth;

        let _ = crate::install_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let discovery = json!({"issuer":issuer,"jwks_uri":format!("{issuer}/jwks")}).to_string();
        let keys = Arc::new(std::sync::RwLock::new(
            json!({"keys":[{"kty":"oct","kid":"v1","alg":"HS256","k":"c2VjcmV0"}]}).to_string(),
        ));
        let fail_upstream = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let jwks_hits = Arc::new(AtomicUsize::new(0));
        let (srv_keys, srv_fail, srv_hits) = (
            Arc::clone(&keys),
            Arc::clone(&fail_upstream),
            Arc::clone(&jwks_hits),
        );
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (discovery, keys, fail_upstream, jwks_hits) = (
                    discovery.clone(),
                    Arc::clone(&srv_keys),
                    Arc::clone(&srv_fail),
                    Arc::clone(&srv_hits),
                );
                tokio::spawn(async move {
                    let service = service_fn(move |req: salvo_core::hyper::Request<_>| {
                        let is_jwks = req.uri().path() == "/jwks";
                        let status = if is_jwks && fail_upstream.load(Ordering::SeqCst) {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::OK
                        };
                        let body = if is_jwks {
                            jwks_hits.fetch_add(1, Ordering::SeqCst);
                            keys.read().unwrap().clone()
                        } else {
                            discovery.clone()
                        };
                        async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CACHE_CONTROL, "max-age=60, must-revalidate")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let decoder = OidcDecoder::builder(&issuer)
            .audience("test-client")
            .allow_symmetric_jwks(true)
            .allow_non_global_ips(true)
            .http_client(test_http_client())
            .build()
            .await
            .unwrap()
            .revalidation_interval(Duration::from_millis(80));
        assert_eq!(jwks_hits.load(Ordering::SeqCst), 1);

        // First probe with forged kid triggers one miss refresh and populates negative cache.
        assert!(decoder.get_kid_retry("forged-kid").await.is_err());
        assert_eq!(jwks_hits.load(Ordering::SeqCst), 2);

        // Wait past the miss cooldown: repeated forged-kid probes hit the negative LRU cache
        // without re-querying JWKS or locking out the miss revalidation window.
        tokio::time::sleep(Duration::from_millis(120)).await;
        for _ in 0..10 {
            assert!(decoder.get_kid_retry("forged-kid").await.is_err());
        }
        assert_eq!(jwks_hits.load(Ordering::SeqCst), 2);

        // Real key rotation to "v2" succeeds immediately on first try because the miss window stayed open.
        *keys.write().unwrap() =
            json!({"keys":[{"kty":"oct","kid":"v2","alg":"HS256","k":"c2VjcmV0"}]}).to_string();
        assert!(decoder.get_kid_retry("v2").await.is_ok());
        assert_eq!(jwks_hits.load(Ordering::SeqCst), 3);

        // When the cache expires and the OIDC JWKS endpoint returns 503, JwtAuth (!force_passed)
        // returns 503 Service Unavailable without a Bearer invalid_token challenge.
        #[handler]
        async fn protected() -> &'static str {
            "ok"
        }
        let mut header = jsonwebtoken::Header::new(Algorithm::HS256);
        header.kid = Some("v2".into());
        let valid_token = jsonwebtoken::encode(
            &header,
            &json!({"iss":issuer,"aud":"test-client","exp":current_time()+3600}),
            &jsonwebtoken::EncodingKey::from_secret(b"secret").unwrap(),
        )
        .unwrap();

        tokio::time::sleep(Duration::from_millis(120)).await;
        fail_upstream.store(true, Ordering::SeqCst);
        decoder
            .cache_state
            .set_response_age(Duration::from_secs(120));

        let auth: JwtAuth<serde_json::Value, _> = JwtAuth::new(decoder);
        let service = Service::new(Router::new().hoop(auth).get(protected));
        let res = TestClient::get("http://localhost/")
            .add_header("authorization", format!("Bearer {valid_token}"), true)
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!res.headers().contains_key("www-authenticate"));

        server.abort();
    }

    #[test]
    fn https_issuer_rejects_downgraded_or_userinfo_jwks_uri() {
        assert!(matches!(
            validate_discovered_jwks_uri(
                "https://issuer.example",
                "https://issuer.example/.well-known/jwks.json"
            ),
            Ok(uri) if uri == "https://issuer.example/.well-known/jwks.json"
        ));
        assert!(matches!(
            validate_discovered_jwks_uri("http://127.0.0.1:8080", "http://127.0.0.1:8080/jwks"),
            Ok(uri) if uri == "http://127.0.0.1:8080/jwks"
        ));

        for (issuer, jwks_uri) in [
            ("https://issuer.example", "http://issuer.example/jwks"),
            ("https://issuer.example", "ftp://issuer.example/jwks"),
            ("https://issuer.example", "https://user@issuer.example/jwks"),
            ("https://user@issuer.example", "https://issuer.example/jwks"),
            ("http://user@127.0.0.1:8080", "http://127.0.0.1:8080/jwks"),
            ("http://127.0.0.1:8080", "http://user@127.0.0.1:8080/jwks"),
            ("ftp://issuer.example", "https://issuer.example/jwks"),
        ] {
            assert!(
                matches!(
                    validate_discovered_jwks_uri(issuer, jwks_uri),
                    Err(JwtAuthError::DiscoverError)
                ),
                "issuer={issuer} jwks_uri={jwks_uri}"
            );
        }
    }

    #[tokio::test]
    async fn builder_and_discovery_reject_userinfo_and_disallowed_schemes_before_fetching_jwks() {
        let _ = crate::install_crypto_provider();
        let bad_issuer_err = OidcDecoder::builder("https://user@issuer.example")
            .audience("test-client")
            .allow_non_global_ips(true)
            .http_client(test_http_client())
            .build()
            .await
            .unwrap_err();
        assert!(matches!(bad_issuer_err, JwtAuthError::DiscoverError));

        for bad_jwks in ["userinfo", "non-http-scheme"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let issuer = format!("http://{addr}");
            let jwks_uri = match bad_jwks {
                "userinfo" => format!("http://user@{addr}/jwks"),
                _ => format!("ftp://{addr}/jwks"),
            };
            let metadata = json!({
                "issuer": issuer,
                "jwks_uri": jwks_uri,
            })
            .to_string();
            let jwks_fetches = Arc::new(AtomicUsize::new(0));
            let srv_fetches = Arc::clone(&jwks_fetches);
            let server = tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let metadata = metadata.clone();
                    let fetches = Arc::clone(&srv_fetches);
                    tokio::spawn(async move {
                        let service = service_fn(move |req: salvo_core::hyper::Request<_>| {
                            let body = if req.uri().path() == "/jwks" {
                                fetches.fetch_add(1, Ordering::SeqCst);
                                r#"{"keys":[]}"#.to_owned()
                            } else {
                                metadata.clone()
                            };
                            async move {
                                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(body))))
                            }
                        });
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            });

            let err = OidcDecoder::builder(&issuer)
                .audience("test-client")
                .allow_non_global_ips(true)
                .http_client(test_http_client())
                .build()
                .await
                .unwrap_err();
            server.abort();
            assert!(
                matches!(err, JwtAuthError::DiscoverError),
                "case={bad_jwks} err={err:?}"
            );
            assert_eq!(jwks_fetches.load(Ordering::SeqCst), 0, "case={bad_jwks}");
        }
    }

    #[tokio::test]
    async fn reject_non_global_ips_blocks_private_loopback_metadata_nat64_and_dns_loopback() {
        use tower::Service as _;

        let _ = crate::install_crypto_provider();

        for global in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "192.0.0.9",
            "192.0.0.10",
            "192.31.196.1",
            "192.52.193.1",
            "192.175.48.1",
            "2606:4700:4700::1111",
            "64:ff9b::5db8:d822",
            "100:0:0:2::1",
            "2001:1::1",
            "2001:1::2",
            "2001:1::3",
            "2001:3::1",
            "2001:4:112::1",
            "2001:20::1",
            "2001:30::1",
            "2620:4f:8000::1",
            "3fff:1000::1",
            "5eff:ffff::1",
            "6000::1",
        ] {
            let ip: IpAddr = global.parse().unwrap();
            assert!(is_globally_routable_ip(ip), "expected global: {global}");
        }

        for disallowed in [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "192.0.0.0",
            "192.0.0.1",
            "192.0.0.8",
            "192.0.0.170",
            "192.0.0.171",
            "192.0.2.1",
            "192.88.99.2",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::93.184.216.34",
            "::ffff:0.0.0.0",
            "::ffff:93.184.216.34",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::7f00:1",
            "64:ff9b:1::7f00:1",
            "64:ff9b:1:0:a:808:800:0",
            "64:ff9b:1::5db8:d822",
            "100::",
            "100::1",
            "100:0:0:1::",
            "100:0:0:1::1",
            "100:0:0:1:ffff:ffff:ffff:ffff",
            "2001::1",
            "2001:1::4",
            "2001:2::1",
            "2001:4:113::1",
            "2001:10::1",
            "2001:40::1",
            "2001:1ff::1",
            "2001:db8::1",
            "2002::1",
            "2002:5db8:d822::1",
            "2002:7f00:1::1",
            "2002:a9fe:a9fe::1",
            "3fff::",
            "3fff::1",
            "3fff:0fff:ffff:ffff:ffff:ffff:ffff:ffff",
            "5f00::",
            "5f00::1",
            "5f00:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            let ip: IpAddr = disallowed.parse().unwrap();
            assert!(
                !is_globally_routable_ip(ip),
                "expected non-global: {disallowed}"
            );
        }

        // Default `OidcDecoder::builder` / `OidcDecoder::new` enforce `reject_non_global_ips(true)`
        // automatically: combining with a custom `http_client` without `.allow_non_global_ips(true)`
        // fails closed, and plain HTTP or non-global literal/localhost issuers are rejected before
        // connecting.
        assert!(OidcDecoder::builder("https://issuer.example").reject_non_global_ips);
        let incompatible = OidcDecoder::builder("https://issuer.example")
            .audience("test-client")
            .http_client(test_http_client())
            .build()
            .await
            .unwrap_err();
        assert!(matches!(
            incompatible,
            JwtAuthError::IncompatibleOidcClientConfig
        ));
        assert!(!incompatible.is_transient_upstream_error());

        // Plain HTTP and literal private/loopback/localhost issuers are rejected by default.
        let http_err = OidcDecoder::new("http://issuer.example", "test-client")
            .await
            .unwrap_err();
        assert!(matches!(http_err, JwtAuthError::DiscoverError));

        for bad_issuer in [
            "https://127.0.0.1:8443",
            "https://169.254.169.254",
            "https://[::1]:8443",
            "https://[fd00:ec2::254]",
            "https://localhost:8443",
            "https://idp.localhost",
        ] {
            let err = OidcDecoder::new(bad_issuer, "test-client")
                .await
                .unwrap_err();
            assert!(
                matches!(err, JwtAuthError::DisallowedOidcAddress(_)),
                "issuer={bad_issuer} err={err:?}"
            );
            assert!(!err.is_transient_upstream_error());
        }

        // `SsrfSafeHttpConnector` blocks both literal IP targets and DNS names resolving to
        // loopback before opening any TCP connection.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let srv_accepts = Arc::clone(&accepts);
        let server = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                srv_accepts.fetch_add(1, Ordering::SeqCst);
            }
        });

        let mut connector = SsrfSafeHttpConnector::new();
        for target in [
            format!("https://127.0.0.1:{}/jwks", addr.port()),
            format!("https://localhost:{}/jwks", addr.port()),
        ] {
            let uri: Uri = target.parse().unwrap();
            let err = connector.call(uri).await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(has_disallowed_address_cause(&err));
        }
        assert_eq!(accepts.load(Ordering::SeqCst), 0);
        server.abort();
    }
}
