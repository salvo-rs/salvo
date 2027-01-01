//! openssl module
use std::fmt::{self, Debug, Formatter};
use std::fs::File;
use std::future::{Ready, ready};
use std::io::{Error as IoError, Read, Result as IoResult};
use std::path::Path;

use futures_util::stream::{Once, Stream, once};
use openssl::pkey::PKey;
use openssl::ssl::{SslAcceptor, SslMethod};
use openssl::x509::X509;

use crate::conn::IntoConfigStream;

pub use openssl::ssl::SslAcceptorBuilder;

/// Private key and certificate
pub struct Keycert {
    key: Vec<u8>,
    cert: Vec<u8>,
}

impl Debug for Keycert {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keycert")
            .field("key", &"[REDACTED]")
            .field("cert", &self.cert)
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
    pub fn with_key(mut self, key: impl Into<Vec<u8>>) -> Self {
        self.key = key.into();
        self
    }

    /// Specify the file path for the TLS certificate to use.
    #[inline]
    pub fn cert_from_path(mut self, path: impl AsRef<Path>) -> IoResult<Self> {
        let mut file = File::open(path.as_ref())?;
        let mut cert = Vec::new();
        file.read_to_end(&mut cert)?;
        self.cert = cert;
        Ok(self)
    }

    /// Sets the Tls certificate via bytes slice
    #[inline]
    #[must_use]
    pub fn with_cert(mut self, cert: impl Into<Vec<u8>>) -> Self {
        self.cert = cert.into();
        self
    }

    /// Get the private key.
    #[inline]
    pub fn key(&mut self) -> IoResult<&[u8]> {
        if self.key.is_empty() {
            Err(IoError::other("empty key"))
        } else {
            Ok(&self.key)
        }
    }

    /// Get the cert.
    #[inline]
    pub fn cert(&mut self) -> IoResult<&[u8]> {
        if self.cert.is_empty() {
            Err(IoError::other("empty cert"))
        } else {
            Ok(&self.cert)
        }
    }
}

#[allow(clippy::vec_init_then_push)]
fn alpn_protocols() -> Vec<u8> {
    #[allow(unused_mut)]
    let mut alpn_protocols: Vec<Vec<u8>> = Vec::with_capacity(3);
    #[cfg(feature = "http2")]
    alpn_protocols.push(b"\x02h2".to_vec());
    #[cfg(feature = "http1")]
    alpn_protocols.push(b"\x08http/1.1".to_vec());
    alpn_protocols.into_iter().flatten().collect()
}

// OpenSSL's selection borrows both inputs. The callback must return a
// slice of the client list, so only consider complete protocol entries.
fn client_protocol<'a>(mut list: &'a [u8], selected: &[u8]) -> Option<&'a [u8]> {
    while let Some((&length, rest)) = list.split_first() {
        if length == 0 {
            return None;
        }
        let (protocol, tail) = rest.split_at_checked(usize::from(length))?;
        if protocol == selected {
            return Some(protocol);
        }
        list = tail;
    }
    None
}

type BuilderModifier = Box<dyn FnMut(&mut SslAcceptorBuilder) + Send + 'static>;
/// Builder to set the configuration for the Tls server.
#[non_exhaustive]
pub struct OpensslConfig {
    /// Key and certificate.
    pub keycert: Keycert,
    /// Builder modifier.
    pub builder_modifier: Option<BuilderModifier>,
    /// Protocols through ALPN (Application-Layer Protocol Negotiation).
    pub alpn_protocols: Vec<u8>,
}

impl Debug for OpensslConfig {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        f.debug_struct("OpensslConfig").finish()
    }
}

impl OpensslConfig {
    /// Creates a new `OpensslConfig`.
    #[inline]
    #[must_use]
    pub fn new(keycert: Keycert) -> Self {
        Self {
            keycert,
            builder_modifier: None,
            alpn_protocols: alpn_protocols(),
        }
    }

    /// Set builder modifier.
    #[must_use]
    pub fn builder_modifier<F>(mut self, modifier: F) -> Self
    where
        F: FnMut(&mut SslAcceptorBuilder) + Send + 'static,
    {
        self.builder_modifier = Some(Box::new(modifier));
        self
    }

    /// Set specific protocols through ALPN (Application-Layer Protocol Negotiation).
    #[inline]
    #[must_use]
    pub fn alpn_protocols(mut self, alpn_protocols: impl Into<Vec<u8>>) -> Self {
        self.alpn_protocols = alpn_protocols.into();
        self
    }

    /// Create [`SslAcceptorBuilder`]
    pub fn create_acceptor_builder(&mut self) -> IoResult<SslAcceptorBuilder> {
        let mut builder = SslAcceptor::mozilla_intermediate(SslMethod::tls())?;

        let mut certs = X509::stack_from_pem(self.keycert.cert()?)?;
        let mut certs = certs.drain(..);
        builder.set_certificate(
            certs
                .next()
                .ok_or_else(|| IoError::other("no leaf certificate"))?
                .as_ref(),
        )?;
        certs.try_for_each(|cert| builder.add_extra_chain_cert(cert))?;
        builder.set_private_key(PKey::private_key_from_pem(self.keycert.key()?)?.as_ref())?;

        // set ALPN protocols
        let alpn_protocols = self.alpn_protocols.clone();
        builder.set_alpn_protos(&self.alpn_protocols)?;
        builder.set_alpn_select_callback(move |_, list| {
            let proto = openssl::ssl::select_next_proto(&alpn_protocols, list)
                .ok_or(openssl::ssl::AlpnError::NOACK)?;
            client_protocol(list, proto).ok_or(openssl::ssl::AlpnError::NOACK)
        });
        if let Some(modifier) = &mut self.builder_modifier {
            modifier(&mut builder);
        }
        Ok(builder)
    }
}

impl TryInto<SslAcceptorBuilder> for OpensslConfig {
    type Error = IoError;

    fn try_into(mut self) -> IoResult<SslAcceptorBuilder> {
        self.create_acceptor_builder()
    }
}

impl IntoConfigStream<Self> for OpensslConfig {
    type Stream = Once<Ready<Self>>;

    fn into_stream(self) -> Self::Stream {
        once(ready(self))
    }
}
impl<T> IntoConfigStream<OpensslConfig> for T
where
    T: Stream<Item = OpensslConfig> + Send + 'static,
{
    type Stream = T;

    fn into_stream(self) -> Self {
        self
    }
}

impl<T> IntoConfigStream<SslAcceptorBuilder> for T
where
    T: Stream<Item = SslAcceptorBuilder> + Send + 'static,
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
    fn alpn_selection_borrows_a_complete_client_entry() {
        let list = b"\x04xh2y\x02h2";
        let selected = client_protocol(list, b"h2").unwrap();
        assert!(std::ptr::eq(selected, &list[6..]));
        assert_eq!(client_protocol(b"\x04xh2y", b"h2"), None);
        assert_eq!(client_protocol(b"\x03h2", b"h2"), None);
        assert_eq!(client_protocol(b"\x00", b""), None);
    }

    #[test]
    fn key_and_cert_from_path_replace_previous_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("key.pem");
        let cert_path = dir.path().join("cert.pem");
        std::fs::write(&key_path, b"new-key").unwrap();
        std::fs::write(&cert_path, b"new-cert").unwrap();

        let mut kc = Keycert::new()
            .with_key(b"stale-key".to_vec())
            .with_cert(b"stale-cert".to_vec())
            .key_from_path(&key_path)
            .unwrap()
            .cert_from_path(&cert_path)
            .unwrap();
        assert_eq!(kc.key().unwrap(), b"new-key");
        assert_eq!(kc.cert().unwrap(), b"new-cert");
    }

    #[test]
    fn keycert_debug_redacts_private_key_bytes() {
        let secret_key = b"-----BEGIN PRIVATE KEY-----\nSUPER-SECRET\n-----END PRIVATE KEY-----";
        let kc = Keycert::new()
            .with_key(secret_key.to_vec())
            .with_cert(b"public-cert".to_vec());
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
