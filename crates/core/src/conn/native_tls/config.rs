//! native_tls module
use std::fmt::{self, Debug, Formatter};
use std::fs::File;
use std::io::{Error as IoError, Result as IoResult, Read};
use std::path::{Path, PathBuf};
use std::future::{ready, Ready};

use futures_util::stream::{once, Once, Stream};

pub use tokio_native_tls::native_tls::Identity;

use crate::conn::IntoConfigStream;

/// Builder to set the configuration for the TLS server.
#[non_exhaustive]
pub struct NativeTlsConfig {
    pkcs12_path: Option<PathBuf>,
    /// The pkcs12 data.
    pub pkcs12: Vec<u8>,
    /// The password for the pkcs12 data.
    pub password: String,
}

impl Debug for NativeTlsConfig {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        f.debug_struct("NativeTlsConfig").finish()
    }
}

impl Default for NativeTlsConfig {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}
impl NativeTlsConfig {
    /// Creates a new `NativeTlsConfig`.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            pkcs12_path: None,
            pkcs12: vec![],
            password: String::new(),
        }
    }

    /// Sets the pkcs12 via File Path, returns [`std::io::Error`] if the file cannot be opened
    #[inline]
    #[must_use]
    pub fn pkcs12_path(mut self, path: impl AsRef<Path>) -> Self {
        self.pkcs12.clear();
        self.pkcs12_path = Some(path.as_ref().into());
        self
    }

    /// Sets the pkcs12 via bytes slice
    #[inline]
    #[must_use]
    pub fn pkcs12(mut self, pkcs12: impl Into<Vec<u8>>) -> Self {
        self.pkcs12_path = None;
        self.pkcs12 = pkcs12.into();
        self
    }
    /// Sets the password
    #[inline]
    #[must_use]
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = password.into();
        self
    }

    fn resolve_pkcs12(&mut self) -> IoResult<&[u8]> {
        if self.pkcs12.is_empty()
            && let Some(path) = &self.pkcs12_path
        {
            let mut file = File::open(path)?;
            let mut pkcs12 = Vec::new();
            file.read_to_end(&mut pkcs12)?;
            self.pkcs12 = pkcs12;
        }
        Ok(&self.pkcs12)
    }

    /// Build identity
    pub fn build_identity(mut self) -> IoResult<Identity> {
        let password = self.password.clone();
        let pkcs12 = self.resolve_pkcs12()?;
        Identity::from_pkcs12(pkcs12, &password).map_err(IoError::other)
    }
}

impl TryInto<Identity> for NativeTlsConfig {
    type Error = IoError;

    fn try_into(self) -> IoResult<Identity> {
        self.build_identity()
    }
}

impl IntoConfigStream<Self> for NativeTlsConfig {
    type Stream = Once<Ready<Self>>;

    fn into_stream(self) -> Self::Stream {
        once(ready(self))
    }
}
impl<T> IntoConfigStream<NativeTlsConfig> for T
where
    T: Stream<Item = NativeTlsConfig> + Send + 'static,
{
    type Stream = T;

    fn into_stream(self) -> Self {
        self
    }
}

impl<T> IntoConfigStream<Identity> for T
where
    T: Stream<Item = Identity> + Send + 'static,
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
    fn pkcs12_and_pkcs12_path_replace_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let p12_path = dir.path().join("identity.p12");
        std::fs::write(&p12_path, b"path-p12").unwrap();

        let mut from_path = NativeTlsConfig::new()
            .pkcs12(b"stale-inline".to_vec())
            .pkcs12_path(&p12_path);
        assert_eq!(from_path.resolve_pkcs12().unwrap(), b"path-p12");

        let mut from_bytes = NativeTlsConfig::new()
            .pkcs12_path(&p12_path)
            .pkcs12(b"fresh-inline".to_vec());
        assert!(from_bytes.pkcs12_path.is_none());
        assert_eq!(from_bytes.resolve_pkcs12().unwrap(), b"fresh-inline");

        let mut empty_override = NativeTlsConfig::new()
            .pkcs12_path(&p12_path)
            .pkcs12(Vec::new());
        assert!(empty_override.pkcs12_path.is_none());
        assert!(empty_override.resolve_pkcs12().unwrap().is_empty());
    }
}
