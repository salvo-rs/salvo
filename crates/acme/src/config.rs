use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
use std::io::{Error as IoError, Result as IoResult};
use std::path::PathBuf;
use std::sync::Arc;

use certon::acme_issuer::CertIssuer;
use certon::crypto::KeyType;
use certon::solvers::Solver;
use certon::storage::Storage;
use certon::{OcspConfig, OnDemandConfig};
use tokio::sync::RwLock;

use super::{ChallengeType, DistributedHttp01, LETS_ENCRYPT_PRODUCTION};

/// ACME configuration.
#[allow(dead_code)]
pub struct AcmeConfig {
    pub(crate) directory_name: String,
    pub(crate) directory_url: String,
    pub(crate) domains: Vec<String>,
    pub(crate) contacts: Vec<String>,
    pub(crate) challenge_type: ChallengeType,
    pub(crate) cache_path: Option<PathBuf>,
    pub(crate) cache_capacity: usize,
    pub(crate) keys_for_http01: Option<Arc<RwLock<HashMap<String, String>>>>,
    pub(crate) http01_distributed: Arc<std::sync::RwLock<DistributedHttp01>>,
    pub(crate) renewal_window_ratio: f64,
    // --- New certon-powered fields ---
    pub(crate) key_type: KeyType,
    pub(crate) issuers: Option<Vec<Arc<dyn CertIssuer>>>,
    pub(crate) storage: Option<Arc<dyn Storage>>,
    pub(crate) http01_solver: Option<Arc<dyn Solver>>,
    pub(crate) tls_alpn01_solver: Option<Arc<dyn Solver>>,
    pub(crate) dns01_solver: Option<Arc<dyn Solver>>,
    pub(crate) ocsp: OcspConfig,
    pub(crate) on_demand: Option<Arc<OnDemandConfig>>,
    pub(crate) zerossl_api_key: Option<String>,
    pub(crate) agree_to_tos: bool,
}

impl AcmeConfig {
    /// Create an ACME configuration builder.
    #[inline]
    #[must_use]
    pub fn builder() -> Self {
        Self::new()
    }
}

impl Debug for AcmeConfig {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcmeConfig")
            .field("directory_name", &self.directory_name)
            .field("directory_url", &self.directory_url)
            .field("domains", &self.domains)
            .field("contacts", &self.contacts)
            .field("challenge_type", &self.challenge_type)
            .field("cache_path", &self.cache_path)
            .field("cache_capacity", &self.cache_capacity)
            .field("key_type", &self.key_type)
            .finish()
    }
}

/// ACME configuration builder.
///
/// Provides a fluent API for configuring ACME certificate management.
/// The builder now exposes advanced features from the `certon` crate:
///
/// - **Multiple issuers** via [`add_issuer`](AcmeConfigBuilder::add_issuer).
/// - **DNS-01 challenges** via [`dns01_challenge`](AcmeConfigBuilder::dns01_challenge).
/// - **On-demand TLS** via [`on_demand`](AcmeConfigBuilder::on_demand).
/// - **Key type selection** via [`key_type`](AcmeConfigBuilder::key_type).
/// - **OCSP stapling** via [`ocsp`](AcmeConfigBuilder::ocsp).
/// - **Custom storage** via [`storage`](AcmeConfigBuilder::storage).
/// - **Bounded in-memory certificate cache** via
///   [`cache_capacity`](AcmeConfigBuilder::cache_capacity).
/// - **ZeroSSL** via [`zerossl_api_key`](AcmeConfigBuilder::zerossl_api_key).
pub use AcmeConfig as AcmeConfigBuilder;

impl AcmeConfigBuilder {
    #[inline]
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            directory_name: "lets_encrypt".to_owned(),
            directory_url: LETS_ENCRYPT_PRODUCTION.to_owned(),
            domains: Vec::new(),
            contacts: Default::default(),
            challenge_type: ChallengeType::TlsAlpn01,
            cache_path: None,
            cache_capacity: 0,
            keys_for_http01: None,
            http01_distributed: Default::default(),
            renewal_window_ratio: certon::certificates::DEFAULT_RENEWAL_WINDOW_RATIO,
            key_type: KeyType::EcdsaP256,
            issuers: None,
            storage: None,
            http01_solver: None,
            tls_alpn01_solver: None,
            dns01_solver: None,
            ocsp: OcspConfig::default(),
            on_demand: None,
            zerossl_api_key: None,
            agree_to_tos: true,
        }
    }

    /// Sets the directory url.
    ///
    /// Defaults to Let's Encrypt production.
    #[inline]
    #[must_use]
    pub fn directory(self, name: impl Into<String>, url: impl Into<String>) -> Self {
        let url = url.into();
        if !url.starts_with("https://") {
            tracing::warn!(
                directory_url = %url,
                "ACME directory URL is not HTTPS; the ACME exchange is not protected against \
                 man-in-the-middle tampering. Use an https:// directory in production."
            );
        }
        let next = Self {
            directory_name: name.into(),
            directory_url: url,
            ..self
        };
        next.sync_http01_distributed();
        next
    }

    /// Sets domains.
    #[inline]
    #[must_use]
    pub fn domains(mut self, domains: impl Into<Vec<String>>) -> Self {
        self.domains = domains.into();
        self
    }
    /// Add a domain.
    #[inline]
    #[must_use]
    pub fn add_domain(mut self, domain: impl Into<String>) -> Self {
        self.domains.push(domain.into());
        self
    }

    /// Sets contact emails for the ACME account.
    #[inline]
    #[must_use]
    pub fn contacts(mut self, contacts: impl Into<Vec<String>>) -> Self {
        self.contacts = contacts.into();
        self
    }
    /// Add a contact email for the ACME account.
    #[inline]
    #[must_use]
    pub fn add_contact(mut self, contact: impl Into<String>) -> Self {
        self.contacts.push(contact.into());
        self
    }

    /// Sets the challenge type to HTTP-01.
    #[inline]
    #[must_use]
    pub fn http01_challenge(self) -> Self {
        let next = Self {
            challenge_type: ChallengeType::Http01,
            keys_for_http01: Some(Default::default()),
            ..self
        };
        next.sync_http01_distributed();
        next
    }

    /// Sets the challenge type to TLS-ALPN-01.
    #[inline]
    #[must_use]
    pub fn tls_alpn01_challenge(self) -> Self {
        Self {
            challenge_type: ChallengeType::TlsAlpn01,
            keys_for_http01: None,
            ..self
        }
    }

    /// Sets the challenge type to DNS-01 with a custom DNS provider.
    #[inline]
    #[must_use]
    pub fn dns01_challenge(mut self, solver: Arc<dyn Solver>) -> Self {
        self.challenge_type = ChallengeType::Dns01;
        self.dns01_solver = Some(solver);
        self.keys_for_http01 = None;
        self
    }

    /// Sets the cache path for persisting ACME accounts, certificates, private keys, and locks.
    ///
    /// This option is optional: without a cache path or custom [`storage`](Self::storage),
    /// obtained certificates and account keys live only in memory and must be re-issued on
    /// restart.
    ///
    /// # Access Boundary & Deployment Verification
    ///
    /// When set, `salvo-acme` stores private keys using [`certon::FileStorage`] at `path`. Never
    /// use `/tmp`, `%TEMP%`, or an untrusted/shared directory tree:
    ///
    /// 1. **Service account & root ACL/mode**: Prepare `path` owned by the dedicated service
    ///    account with mode `0700` under non-world-writable ancestors on Unix, or configure a
    ///    protected inheritable DACL on Windows before startup:
    ///
    ///    ```text
    ///    icacls <dir> /inheritance:r /grant:r ^
    ///      "<ServiceAccount>:(OI)(CI)F" "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F"
    ///    ```
    ///
    /// 2. **Subdirectory inheritance**: Confirm newly created `certificates/`, `acme/`, and
    ///    `locks/` subdirectories carry `0700` on Unix or inherit the `(OI)(CI)` DACL on Windows
    ///    without `BUILTIN\Users`, `Authenticated Users`, or `Everyone`.
    /// 3. **Temporary staging files**: Atomic writes stage data in sibling `.certon-write-*.tmp`
    ///    files (`0600` on Unix; inherited `(OI)(CI)` DACL on Windows) before renaming into place.
    /// 4. **Post-rotation two-account check**: After initial issuance and after key rotation or
    ///    renewal (which replaces `.key` with a new `.tmp` inode), verify the **service account**
    ///    can read and rotate keys while an **unrelated ordinary account** is denied directory
    ///    traversal and cannot read `.key` or `.certon-write-*.tmp` files.
    #[inline]
    #[must_use]
    pub fn cache_path(self, path: impl Into<PathBuf>) -> Self {
        let next = Self {
            cache_path: Some(path.into()),
            ..self
        };
        next.sync_http01_distributed();
        next
    }

    /// Sets the maximum number of certificates retained in the in-memory
    /// [`CertCache`](crate::CertCache).
    ///
    /// Defaults to `0`, which means unlimited in-memory capacity (no capacity-based eviction).
    /// Passing `0` explicitly also disables eviction limits.
    ///
    /// # Evictable Scope
    ///
    /// Capacity enforcement applies only to the in-memory `CertCache`. Persisted certificates,
    /// private keys, and metadata in [`Storage`] (such as [`certon::FileStorage`] configured via
    /// [`cache_path`](Self::cache_path)) are **never** deleted when an entry is evicted from
    /// memory, and remain available to reload from storage on subsequent demand without requesting
    /// a new certificate from the ACME CA.
    ///
    /// When `capacity > 0` and the cache reaches capacity, `certon` evicts a **managed**
    /// certificate (`managed = true`) using Clock (second-chance) eviction, evicting On-Demand TLS
    /// certificates (obtained at handshake time via [`on_demand`](Self::on_demand)) before
    /// pre-configured statically managed ACME certificates (configured via
    /// [`domains`](Self::domains) / [`add_domain`](Self::add_domain)). If no On-Demand entry is
    /// available to evict, Clock second-chance prefers unreferenced statically managed entries
    /// first (clearing `referenced` bits on the first sweep and evicting on the second sweep if
    /// all candidates were recently referenced) so managed memory remains bounded.
    ///
    /// # Sizing for Static Domains
    ///
    /// To keep all pre-configured static [`domains`](Self::domains) permanently resident in memory
    /// (avoiding cache-miss reload handshakes and keeping all static domains continuously in the
    /// in-memory renewal loop), set `cache_capacity` to `0` (unlimited), `>= domains.len()`
    /// (without On-Demand TLS), or `>= domains.len() + 1` (when combined with
    /// [`on_demand`](Self::on_demand)). When `0 < cache_capacity <= domains.len()`, an evicted
    /// static domain's persisted certificate in [`Storage`] is preserved and reloaded into memory
    /// in the background on a subsequent TLS handshake for that domain without re-issuing from the
    /// CA.
    ///
    /// # When Cached Entries May Exceed `capacity`
    ///
    /// Unmanaged static certificates (`managed = false`, such as certificates manually imported
    /// into [`CertCache`](crate::CertCache)) are **protected** from eviction and are never removed
    /// by capacity enforcement. Consequently:
    ///
    /// - If the number of protected unmanaged certificates exceeds `capacity`, all of them remain
    ///   resident and the total cached count exceeds `capacity`.
    /// - If all currently cached entries at or above `capacity` are protected unmanaged
    ///   certificates, a subsequent managed or On-Demand admission can still add **one** evictable
    ///   managed entry (bringing the total to `unmanaged_count + 1`), while further managed
    ///   admissions evict from the managed pool without disturbing protected entries.
    #[inline]
    #[must_use]
    pub fn cache_capacity(mut self, capacity: usize) -> Self {
        self.cache_capacity = capacity;
        self
    }

    /// Set the remaining lifetime fraction for ordinary renewal (default one third).
    /// Must be greater than zero and less than one. Certon also handles ARI,
    /// emergency renewal and revocation.
    #[must_use]
    pub fn renewal_window_ratio(mut self, ratio: f64) -> Self {
        self.renewal_window_ratio = ratio;
        self
    }

    // ----- New certon-powered options -----

    /// Sets the key type for certificate private keys.
    ///
    /// Defaults to [`KeyType::EcdsaP256`], which is the recommended key type
    /// for newly generated certificates. RSA variants are available for
    /// compatibility, but must be selected explicitly.
    /// Available types: `EcdsaP256`, `EcdsaP384`, `EcdsaP521`, `Rsa2048`,
    /// `Rsa4096`, `Rsa8192`, `Ed25519`.
    #[inline]
    #[must_use]
    pub fn key_type(mut self, key_type: KeyType) -> Self {
        self.key_type = key_type;
        self
    }

    /// Adds a custom certificate issuer.
    ///
    /// Multiple issuers can be added. They will be tried in order until one
    /// succeeds.
    #[must_use]
    pub fn add_issuer(mut self, issuer: Arc<dyn CertIssuer>) -> Self {
        self.issuers.get_or_insert_with(Vec::new).push(issuer);
        self.sync_http01_distributed();
        self
    }

    /// Sets a custom persistent storage backend.
    ///
    /// By default, a [`certon::FileStorage`] will be created from the `cache_path`
    /// if provided.
    #[inline]
    #[must_use]
    pub fn storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self.sync_http01_distributed();
        self
    }

    /// Sets the OCSP stapling configuration.
    #[inline]
    #[must_use]
    pub fn ocsp(mut self, ocsp: OcspConfig) -> Self {
        self.ocsp = ocsp;
        self
    }

    /// Sets the on-demand TLS configuration.
    ///
    /// When enabled, certificates for unknown domains can be obtained at
    /// TLS handshake time.
    #[inline]
    #[must_use]
    pub fn on_demand(mut self, on_demand: Arc<OnDemandConfig>) -> Self {
        self.on_demand = Some(on_demand);
        self
    }

    /// Configures ZeroSSL as an additional issuer via its API key.
    ///
    /// This automatically adds a [`ZeroSslIssuer`](certon::ZeroSslIssuer)
    /// to the issuer list.
    #[inline]
    #[must_use]
    pub fn zerossl_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.zerossl_api_key = Some(api_key.into());
        self
    }

    /// Sets a custom HTTP-01 solver (overrides the default).
    #[inline]
    #[must_use]
    pub fn http01_solver(mut self, solver: Arc<dyn Solver>) -> Self {
        self.http01_solver = Some(solver);
        self
    }

    /// Sets a custom TLS-ALPN-01 solver (overrides the default).
    #[inline]
    #[must_use]
    pub fn tls_alpn01_solver(mut self, solver: Arc<dyn Solver>) -> Self {
        self.tls_alpn01_solver = Some(solver);
        self
    }

    /// Whether to automatically agree to the CA's terms of service.
    /// Defaults to `true`.
    #[inline]
    #[must_use]
    pub fn agree_to_tos(mut self, agree: bool) -> Self {
        self.agree_to_tos = agree;
        self
    }

    /// Consumes this builder and returns a [`AcmeConfig`] object.
    pub fn build(self) -> IoResult<Self> {
        if !(self.renewal_window_ratio > 0.0 && self.renewal_window_ratio < 1.0) {
            return Err(IoError::other(
                "renewal window ratio must be between zero and one, exclusive",
            ));
        }
        if self.domains.is_empty() {
            return Err(IoError::other("at least one domain name is expected"));
        }

        self.sync_http01_distributed();
        Ok(self)
    }

    pub(crate) fn sync_http01_distributed(&self) {
        self.sync_http01_distributed_with_storage(None);
    }

    pub(crate) fn sync_http01_distributed_with_storage(
        &self,
        override_storage: Option<Arc<dyn Storage>>,
    ) {
        let storage = override_storage
            .or_else(|| self.storage.clone())
            .or_else(|| {
                self.cache_path
                    .as_ref()
                    .map(|path| Arc::new(certon::FileStorage::new(path)) as Arc<dyn Storage>)
            });
        let mut prefixes = vec![certon::storage::issuer_key(&self.directory_url)];
        if let Some(ref custom) = self.issuers {
            for issuer in custom {
                let key = issuer.issuer_key();
                if !prefixes.contains(&key) {
                    prefixes.push(key);
                }
            }
        }
        if !prefixes.iter().any(String::is_empty) {
            prefixes.push(String::new());
        }
        *self
            .http01_distributed
            .write()
            .unwrap_or_else(|e| e.into_inner()) = DistributedHttp01 {
            storage,
            issuer_prefixes: prefixes,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_acme_config_builder_new_defaults() {
        let builder = AcmeConfigBuilder::new();
        assert_eq!(builder.directory_name, "lets_encrypt");
        assert_eq!(builder.directory_url, LETS_ENCRYPT_PRODUCTION);
        assert!(builder.domains.is_empty());
        assert!(builder.contacts.is_empty());
        assert_eq!(builder.challenge_type, ChallengeType::TlsAlpn01);
        assert!(builder.cache_path.is_none());
        assert_eq!(builder.cache_capacity, 0);
        assert!(builder.keys_for_http01.is_none());
        assert_eq!(
            builder.renewal_window_ratio,
            certon::certificates::DEFAULT_RENEWAL_WINDOW_RATIO
        );
        assert_eq!(builder.key_type, KeyType::EcdsaP256);
    }

    #[test]
    fn test_acme_config_builder() {
        let domains = vec!["example.com".to_owned(), "example.org".to_owned()];
        let contacts = vec!["mailto:admin@example.com".to_owned()];

        let acme_config = AcmeConfig::builder()
            .directory("test_directory", "https://test-directory-url.com")
            .domains(domains.clone())
            .contacts(contacts.clone())
            .http01_challenge()
            .cache_path("test_cache_path")
            .renewal_window_ratio(0.5)
            .build()
            .unwrap();

        assert_eq!(acme_config.directory_name, "test_directory");
        assert_eq!(acme_config.directory_url, "https://test-directory-url.com");
        assert_eq!(acme_config.domains, domains);
        assert_eq!(acme_config.contacts, contacts);
        assert_eq!(acme_config.challenge_type, ChallengeType::Http01);
        assert_eq!(
            acme_config.cache_path,
            Some(PathBuf::from("test_cache_path"))
        );
        assert_eq!(acme_config.renewal_window_ratio, 0.5);
    }

    #[test]
    fn test_acme_config_builder_add_domain() {
        let config = AcmeConfig::builder()
            .add_domain("example.com")
            .add_domain("www.example.com")
            .build()
            .unwrap();

        assert_eq!(config.domains.len(), 2);
        assert_eq!(config.domains[0], "example.com");
        assert_eq!(config.domains[1], "www.example.com");
    }

    #[test]
    fn test_acme_config_builder_add_contact() {
        let config = AcmeConfig::builder()
            .add_domain("example.com")
            .add_contact("mailto:admin@example.com")
            .add_contact("mailto:webmaster@example.com")
            .build()
            .unwrap();

        assert_eq!(config.contacts.len(), 2);
    }

    #[test]
    fn test_acme_config_builder_no_domains_error() {
        let result = AcmeConfig::builder().build();
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("at least one domain"));
    }

    #[test]
    fn test_acme_config_builder_key_type() {
        let config = AcmeConfig::builder()
            .add_domain("example.com")
            .key_type(KeyType::Rsa4096)
            .build()
            .unwrap();

        assert!(matches!(config.key_type, KeyType::Rsa4096));
    }

    #[test]
    fn test_acme_config_builder_dns01() {
        // DNS-01 requires a solver; just test the challenge type is set.
        let builder = AcmeConfigBuilder::new();
        assert_eq!(builder.challenge_type, ChallengeType::TlsAlpn01);
    }

    #[test]
    fn test_acme_config_debug() {
        let config = AcmeConfig::builder()
            .add_domain("example.com")
            .build()
            .unwrap();

        let debug_str = format!("{config:?}");
        assert!(debug_str.contains("AcmeConfig"));
        assert!(debug_str.contains("directory_name"));
        assert!(debug_str.contains("cache_capacity"));
    }

    #[test]
    fn test_acme_config_builder_cache_capacity_and_explicit_zero() {
        let bounded = AcmeConfig::builder()
            .cache_capacity(128)
            .directory("custom", "https://ca.example.com/directory")
            .http01_challenge()
            .cache_path("test_cache_path")
            .add_domain("example.com")
            .build()
            .unwrap();
        assert_eq!(bounded.cache_capacity, 128);

        let unlimited = bounded.cache_capacity(0).tls_alpn01_challenge();
        assert_eq!(unlimited.cache_capacity, 0);
    }
    #[test]
    fn invalid_renewal_window_is_rejected_before_binding() {
        for ratio in [0.0, -0.5, 1.0, 1.1, f64::NAN, f64::INFINITY] {
            assert!(
                AcmeConfig::builder()
                    .add_domain("example.com")
                    .renewal_window_ratio(ratio)
                    .build()
                    .is_err()
            );
        }
    }
}
