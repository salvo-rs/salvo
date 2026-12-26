//! `RustlsListener` and utils.
use std::io::{Error as IoError, Result as IoResult};
use std::sync::Arc;

use rustls::RootCertStore;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::server::TlsStream;

use super::{ConnCtrl, HandshakeStream, TlsInfo};
use crate::fuse::FuseConfig;

pub(crate) mod config;
pub use config::{Keycert, RustlsConfig, ServerConfig};

mod listener;
pub use listener::{RustlsAcceptor, RustlsListener};

/// Wraps a rustls accept future for a Salvo TLS transport adapter.
///
/// Authenticated TLS metadata and negotiated ALPN are recorded on the connection
/// control before the stream can be read by HTTP protocol detection. The supplied
/// fuse configuration continues to govern handshake deadlines and cancellation.
#[doc(hidden)]
#[must_use]
pub fn accept_tls<S>(
    accept: tokio_rustls::Accept<S>,
    fuse_config: Option<FuseConfig>,
    conn_ctrl: ConnCtrl,
) -> HandshakeStream<TlsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    HandshakeStream::new(
        async move {
            let stream = accept.await?;
            conn_ctrl.set_tls_info(TlsInfo::from_rustls(stream.get_ref().1));
            Ok(stream)
        },
        fuse_config,
    )
}

/// Returns the [`CryptoProvider`] used to build rustls configurations.
///
/// rustls needs to know which cryptographic backend to use. It can pick one on its own only
/// when exactly one of its `aws-lc-rs` and `ring` features is enabled in the whole dependency
/// graph. As soon as another crate pulls in the other backend, cargo feature unification makes
/// the choice ambiguous and rustls panics with *"Could not automatically determine the
/// process-level `CryptoProvider` from Rustls crate features"*.
///
/// Salvo does not rely on automatic selection:
///
/// - If the application already installed a process level provider through
///   [`CryptoProvider::install_default`] (a FIPS or HSM backed one, for instance), it is reused
///   as is.
/// - Otherwise a provider is built from Salvo's own `aws-lc-rs` / `ring` features and passed
///   explicitly to rustls. It is **not** installed as the process default, so the application
///   remains free to install whichever provider it wants, whenever it wants.
///
/// `aws-lc-rs` wins when both features are on, matching Salvo's own default and the backend the
/// certified keys are already signed with in [`RustlsConfig`].
///
/// This is also the provider to pass to other rustls based libraries used alongside Salvo, so
/// that the whole application agrees on a single backend.
///
/// # Panics
///
/// When neither backend feature is enabled, install a process provider before
/// calling this convenience function. Server configuration returns an I/O
/// error if no provider is available.
#[must_use]
pub fn default_crypto_provider() -> Arc<CryptoProvider> {
    try_crypto_provider().expect("a rustls crypto provider is required")
}

fn try_crypto_provider() -> IoResult<Arc<CryptoProvider>> {
    if let Some(provider) = CryptoProvider::get_default() {
        return Ok(Arc::clone(provider));
    }

    #[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))]
    {
        Err(IoError::other(
            "install a rustls CryptoProvider or enable aws-lc-rs or ring",
        ))
    }
    #[cfg(feature = "aws-lc-rs")]
    {
        Ok(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
    }
    #[cfg(all(not(feature = "aws-lc-rs"), feature = "ring"))]
    {
        Ok(Arc::new(rustls::crypto::ring::default_provider()))
    }
}

pub(crate) fn read_trust_anchor(trust_anchor: &[u8]) -> IoResult<RootCertStore> {
    let certs = CertificateDer::pem_slice_iter(trust_anchor)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| IoError::other(format!("failed to parse PEM: {e}")))?;

    let mut store = RootCertStore::empty();
    for cert in certs {
        store.add(cert).map_err(IoError::other)?;
    }
    Ok(store)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_rustls::TlsConnector;
    use tokio_rustls::rustls::ClientConfig;
    use tokio_rustls::rustls::pki_types::ServerName;

    use super::*;
    use crate::conn::{Accepted, Acceptor, Listener, TcpListener};

    #[tokio::test]
    async fn test_rustls_listener() {
        // No `CryptoProvider::install_default()` call here on purpose: both the listener and the
        // client below must work without a process level provider being installed.
        let mut acceptor = TcpListener::new("127.0.0.1:0")
            .rustls(RustlsConfig::new(
                Keycert::new()
                    .key_from_path("certs/key.pem")
                    .unwrap()
                    .cert_from_path("certs/cert.pem")
                    .unwrap(),
            ))
            .bind()
            .await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();

        tokio::spawn(async move {
            let stream = TcpStream::connect(addr).await.unwrap();
            let trust_anchor = include_bytes!("../../certs/chain.pem");
            let client_config = ClientConfig::builder_with_provider(default_crypto_provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(read_trust_anchor(trust_anchor.as_slice()).unwrap())
                .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(client_config));
            let mut tls_stream = connector
                .connect(ServerName::try_from("testserver.com").unwrap(), stream)
                .await
                .unwrap();
            tls_stream.write_i32(518).await.unwrap();
        });

        let Accepted { mut stream, .. } = acceptor.accept(None).await.unwrap();
        assert_eq!(stream.read_i32().await.unwrap(), 518);
    }
}
