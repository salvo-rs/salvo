//! rustls module
use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
use std::fs::File;
use std::future::{Ready, ready};
use std::io::{Error as IoError, Read, Result as IoResult};
use std::path::Path;
use std::sync::Arc;

use futures_util::stream::{Once, Stream, once};
use tokio_rustls::rustls::SupportedProtocolVersion;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert, WebPkiClientVerifier};
use tokio_rustls::rustls::sign::CertifiedKey;

pub use tokio_rustls::rustls::server::ServerConfig;

use crate::{IntoVecString, conn::IntoConfigStream};

use super::{read_trust_anchor, try_crypto_provider};

/// Private key and certificate
#[derive(Clone)]
#[non_exhaustive]
pub struct Keycert {
    /// Private key.
    pub key: Vec<u8>,
    /// Certificate.
    pub cert: Vec<u8>,
    /// OCSP response.
    pub ocsp_resp: Vec<u8>,
}

impl Debug for Keycert {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keycert")
            .field("key", &"[REDACTED]")
            .field("cert", &self.cert)
            .field("ocsp_resp", &self.ocsp_resp)
            .finish()
    }
}

impl Default for Keycert {
    fn default() -> Self {
        Self::new()
    }
}

impl Keycert {
    /// Create a new keycert.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            key: vec![],
            cert: vec![],
            ocsp_resp: vec![],
        }
    }
    /// Sets the Tls private key via File Path, returns [`IoError`] if the file cannot be open.
    #[inline]
    pub fn key_from_path(mut self, path: impl AsRef<Path>) -> IoResult<Self> {
        let mut file = File::open(path.as_ref())?;
        let mut key = Vec::new();
        file.read_to_end(&mut key)?;
        self.key = key;
        Ok(self)
    }

    /// Sets the Tls private key via bytes slice.
    #[inline]
    #[must_use]
    pub fn key(mut self, key: impl Into<Vec<u8>>) -> Self {
        self.key = key.into();
        self
    }

    /// Specify the file path for the TLS certificate to use.
    #[inline]
    pub fn cert_from_path(mut self, path: impl AsRef<Path>) -> IoResult<Self> {
        let mut file = File::open(path)?;
        let mut cert = Vec::new();
        file.read_to_end(&mut cert)?;
        self.cert = cert;
        Ok(self)
    }

    /// Sets the Tls certificate via bytes slice
    #[inline]
    #[must_use]
    pub fn cert(mut self, cert: impl Into<Vec<u8>>) -> Self {
        self.cert = cert.into();
        self
    }

    /// Get ocsp_resp.
    #[inline]
    #[must_use]
    pub fn ocsp_resp(&self) -> &[u8] {
        &self.ocsp_resp
    }

    fn build_certified_key(&self, provider: &CryptoProvider) -> IoResult<CertifiedKey> {
        let cert = CertificateDer::pem_slice_iter(&self.cert)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| IoError::other(format!("failed to parse certificate pem: {e}")))?;

        if cert.is_empty() {
            return Err(IoError::other("no certificates found in pem data"));
        }

        let key = PrivateKeyDer::from_pem_slice(&self.key)
            .map_err(|e| IoError::other(format!("failed to parse private key pem: {e}")))?;

        let key = provider
            .key_provider
            .load_private_key(key)
            .map_err(|e| IoError::other(format!("invalid private key: {e}")))?;

        Ok(CertifiedKey {
            cert,
            key,
            ocsp: if !self.ocsp_resp.is_empty() {
                Some(self.ocsp_resp.clone())
            } else {
                None
            },
        })
    }
}

/// Tls client authentication configuration.
#[derive(Clone, Debug)]
pub enum TlsClientAuth {
    /// No client auth.
    Off,
    /// Allow any anonymous or authenticated client.
    Optional(Vec<u8>),
    /// Allow any authenticated client.
    Required(Vec<u8>),
}

#[allow(clippy::vec_init_then_push)]
fn alpn_protocols() -> Vec<Vec<u8>> {
    #[allow(unused_mut)]
    let mut alpn_protocols = Vec::with_capacity(3);
    #[cfg(feature = "http2")]
    alpn_protocols.push(b"h2".to_vec());
    #[cfg(feature = "http1")]
    alpn_protocols.push(b"http/1.1".to_vec());
    alpn_protocols
}

/// Builder to set the configuration for the TLS server.
///
/// Use [`client_auth_required`](Self::client_auth_required) or
/// [`client_auth_optional`](Self::client_auth_optional) with PEM-encoded client
/// CA certificates to enable mTLS. After the handshake, handlers can read the
/// client certificate chain through [`Request::tls_info`](crate::Request::tls_info)
/// and apply application-specific authorization. Certificate authentication does
/// not grant access to every resource automatically.
#[derive(Clone, Debug)]
pub struct RustlsConfig {
    /// Fallback keycert.
    pub fallback: Option<Keycert>,
    /// Keycerts.
    pub keycerts: HashMap<Vec<String>, Keycert>,
    /// Client auth.
    pub client_auth: TlsClientAuth,
    /// Protocols through ALPN (Application-Layer Protocol Negotiation).
    pub alpn_protocols: Vec<Vec<u8>>,
    /// Supported TLS versions.
    pub tls_versions: &'static [&'static SupportedProtocolVersion],
}

impl RustlsConfig {
    /// Creates a new `RustlsConfig`.
    #[inline]
    #[must_use]
    pub fn new(fallback: impl Into<Option<Keycert>>) -> Self {
        Self {
            fallback: fallback.into(),
            keycerts: HashMap::new(),
            client_auth: TlsClientAuth::Off,
            alpn_protocols: alpn_protocols(),
            tls_versions: tokio_rustls::rustls::ALL_VERSIONS,
        }
    }

    /// Sets PEM-encoded client CA certificates for optional TLS authentication from a file.
    ///
    /// Anonymous and authenticated clients will be accepted. If no trust anchor is provided by any
    /// of the `client_auth_` methods, then client authentication is disabled by default.
    /// A presented but invalid certificate is rejected during the handshake. Anonymous
    /// requests have an empty certificate chain in [`Request::tls_info`](crate::Request::tls_info).
    pub fn client_auth_optional_path(mut self, path: impl AsRef<Path>) -> IoResult<Self> {
        let mut data = vec![];
        let mut file = File::open(path)?;
        file.read_to_end(&mut data)?;
        self.client_auth = TlsClientAuth::Optional(data);
        Ok(self)
    }

    /// Sets PEM-encoded client CA certificates for optional TLS authentication.
    ///
    /// Anonymous and authenticated clients will be accepted. If no trust anchor is provided by any
    /// of the `client_auth_` methods, then client authentication is disabled by default.
    /// A presented but invalid certificate is rejected during the handshake. Anonymous
    /// requests have an empty certificate chain in [`Request::tls_info`](crate::Request::tls_info).
    #[must_use]
    pub fn client_auth_optional(mut self, trust_anchor: impl Into<Vec<u8>>) -> Self {
        self.client_auth = TlsClientAuth::Optional(trust_anchor.into());
        self
    }

    /// Sets PEM-encoded client CA certificates for required TLS authentication from a file.
    ///
    /// Only authenticated clients will be accepted. If no trust anchor is provided by any of the
    /// `client_auth_` methods, then client authentication is disabled by default.
    /// Missing or invalid certificates fail the handshake before an HTTP handler runs.
    /// Handlers can inspect the chain using [`Request::tls_info`](crate::Request::tls_info).
    pub fn client_auth_required_path(mut self, path: impl AsRef<Path>) -> IoResult<Self> {
        let mut data = vec![];
        let mut file = File::open(path)?;
        file.read_to_end(&mut data)?;
        self.client_auth = TlsClientAuth::Required(data);
        Ok(self)
    }

    /// Sets PEM-encoded client CA certificates for required TLS authentication.
    ///
    /// Only authenticated clients will be accepted. If no trust anchor is provided by any of the
    /// `client_auth_` methods, then client authentication is disabled by default.
    /// Missing or invalid certificates fail the handshake before an HTTP handler runs.
    /// Handlers can inspect the chain using [`Request::tls_info`](crate::Request::tls_info).
    #[inline]
    #[must_use]
    pub fn client_auth_required(mut self, trust_anchor: impl Into<Vec<u8>>) -> Self {
        self.client_auth = TlsClientAuth::Required(trust_anchor.into());
        self
    }

    /// Add a keycert for the given SNI name(s).
    ///
    /// The `name` parameter accepts either a single domain name (`str`) or multiple domain names (`Vec<str>`).
    ///
    /// Wildcard domains are supported and must start with `*.` (e.g., `*.example.com`).
    ///
    /// # Wildcard Matching
    ///
    /// Wildcard domains match only one level of subdomain:
    /// - `*.example.com` matches `a.example.com` and `b.example.com`
    /// - `*.example.com` does NOT match `a.b.example.com`
    #[inline]
    #[must_use]
    pub fn keycert(mut self, name: impl IntoVecString, keycert: Keycert) -> Self {
        self.keycerts.insert(name.into_vec_string(), keycert);
        self
    }

    /// Set specific protocols through ALPN (Application-Layer Protocol Negotiation).
    #[inline]
    #[must_use]
    pub fn alpn_protocols(mut self, alpn_protocols: impl Into<Vec<Vec<u8>>>) -> Self {
        self.alpn_protocols = alpn_protocols.into();
        self
    }

    /// Set specific TLS versions supported.
    #[inline]
    #[must_use]
    pub fn tls_versions(
        mut self,
        tls_versions: &'static [&'static SupportedProtocolVersion],
    ) -> Self {
        self.tls_versions = tls_versions;
        self
    }

    /// ServerConfig
    pub(crate) fn build_server_config(mut self) -> IoResult<ServerConfig> {
        let provider = try_crypto_provider()?;
        let fallback = self
            .fallback
            .as_mut()
            .map(|fallback| fallback.build_certified_key(&provider))
            .transpose()?
            .map(Arc::new);
        let mut literal_certified_keys = HashMap::new();
        let mut wildcard_certified_keys = HashMap::new();
        for (name, keycert) in &mut self.keycerts {
            let certified_key = Arc::new(keycert.build_certified_key(&provider)?);
            for domain in name {
                if domain.starts_with("*.") {
                    wildcard_certified_keys.insert(
                        domain.trim_start_matches("*.").to_ascii_lowercase(),
                        certified_key.clone(),
                    );
                } else {
                    literal_certified_keys
                        .insert(domain.to_ascii_lowercase(), certified_key.clone());
                }
            }
        }

        let client_auth = match &self.client_auth {
            TlsClientAuth::Off => WebPkiClientVerifier::no_client_auth(),
            TlsClientAuth::Optional(trust_anchor) => {
                WebPkiClientVerifier::builder_with_provider(
                    read_trust_anchor(trust_anchor)?.into(),
                    provider.clone(),
                )
                    .allow_unauthenticated()
                    .build()
                    .map_err(|e| IoError::other(format!("failed to build server config: {e}")))?
            }
            TlsClientAuth::Required(trust_anchor) => {
                WebPkiClientVerifier::builder_with_provider(
                    read_trust_anchor(trust_anchor)?.into(),
                    provider.clone(),
                )
                    .build()
                    .map_err(|e| IoError::other(format!("failed to build server config: {e}")))?
            }
        };

        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(self.tls_versions)
            .map_err(|e| IoError::other(format!("failed to build server config: {e}")))?
            .with_client_cert_verifier(client_auth)
            .with_cert_resolver(Arc::new(CertResolver {
                literal_certified_keys,
                wildcard_certified_keys,
                fallback,
            }));
        config.alpn_protocols = self.alpn_protocols;
        Ok(config)
    }

    cfg_feature! {
        #![feature = "quinn"]
        /// Build quinn server config.
        pub fn build_quinn_config(self) -> IoResult<crate::conn::quinn::ServerConfig> {
            self.try_into()
        }
    }
}

impl TryInto<ServerConfig> for RustlsConfig {
    type Error = IoError;

    fn try_into(self) -> IoResult<ServerConfig> {
        self.build_server_config()
    }
}

cfg_feature! {
    #![feature = "quinn"]
    impl TryInto<crate::conn::quinn::ServerConfig> for RustlsConfig {
        type Error = IoError;

        fn try_into(self) -> IoResult<crate::conn::quinn::ServerConfig> {
            let mut config = self.build_server_config()?;
            // HTTP/3 is carried by QUIC, never by the TCP TLS listener.
            config.alpn_protocols.retain(|protocol| !matches!(protocol.as_slice(), b"h2" | b"http/1.1"));
            if config.alpn_protocols.is_empty() {
                config.alpn_protocols.push(b"h3".to_vec());
            }
            let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(config).map_err(|_|IoError::other( "failed to build quinn server config"))?;
            Ok(crate::conn::quinn::ServerConfig::with_crypto(Arc::new(crypto)))
        }
    }
}

#[derive(Debug)]
pub(crate) struct CertResolver {
    fallback: Option<Arc<CertifiedKey>>,
    literal_certified_keys: HashMap<String, Arc<CertifiedKey>>,
    wildcard_certified_keys: HashMap<String, Arc<CertifiedKey>>,
}

impl ResolvesServerCert for CertResolver {
    fn resolve(&self, client_hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        client_hello
            .server_name()
            .and_then(|name| {
                let name = name.to_ascii_lowercase();
                if let Some(certified_key) = self.literal_certified_keys.get(&name) {
                    Some(Arc::clone(certified_key))
                } else {
                    // Check for wildcard match
                    name.split_once('.')
                        .and_then(|(_, rest)| self.wildcard_certified_keys.get(rest).cloned())
                }
            })
            .or_else(|| self.fallback.clone())
    }
}

impl IntoConfigStream<Self> for RustlsConfig {
    type Stream = Once<Ready<Self>>;

    fn into_stream(self) -> Self::Stream {
        once(ready(self))
    }
}
impl<T> IntoConfigStream<RustlsConfig> for T
where
    T: Stream<Item = RustlsConfig> + Send + 'static,
{
    type Stream = T;

    fn into_stream(self) -> Self {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_and_cert_from_path_replace_previous_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key.pem");
        let cert_path = dir.path().join("cert.pem");
        std::fs::write(&key_path, b"new-key").unwrap();
        std::fs::write(&cert_path, b"new-cert").unwrap();

        let kc = Keycert::new()
            .key(b"stale-key".to_vec())
            .cert(b"stale-cert".to_vec())
            .key_from_path(&key_path)
            .unwrap()
            .cert_from_path(&cert_path)
            .unwrap();
        assert_eq!(kc.key, b"new-key");
        assert_eq!(kc.cert, b"new-cert");
    }

    #[test]
    fn keycert_debug_redacts_private_key_bytes() {
        let secret_key = b"-----BEGIN PRIVATE KEY-----\nSUPER-SECRET\n-----END PRIVATE KEY-----";
        let kc = Keycert::new()
            .key(secret_key.to_vec())
            .cert(b"public-cert".to_vec());
        let formatted = format!("{kc:?}");
        assert!(formatted.contains("[REDACTED]"), "{formatted}");
        assert!(
            !formatted.contains(&format!("{secret_key:?}")),
            "Debug output must not contain private key byte slice: {formatted}"
        );
        assert!(
            !formatted.contains("83, 85, 80, 69, 82"),
            "Debug output must not leak raw private key bytes: {formatted}"
        );
    }
}
