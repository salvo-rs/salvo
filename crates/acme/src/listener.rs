use std::collections::HashSet;
use std::fmt::{self, Debug, Formatter};
use std::io::Result as IoResult;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use certon::crypto::KeyType;
use certon::handshake::CertResolver;
use certon::solvers::Solver;
use certon::storage::Storage;
use certon::{AcmeIssuer, FileStorage, OcspConfig, OnDemandConfig, ZeroSslIssuer};
use salvo_core::conn::tcp::{DynTcpAcceptor, TcpCoupler, ToDynTcpAcceptor};
use salvo_core::conn::{Accepted, Acceptor, HandshakeStream, Holding, Listener};
use salvo_core::fuse::ArcFusePolicy;
use salvo_core::http::Version;
use salvo_core::http::uri::Scheme;
use salvo_core::{Result as CoreResult, Router, cfg_feature};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert, ServerConfig};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::server::TlsStream;

use super::config::{AcmeConfig, AcmeConfigBuilder};
use super::{ChallengeType, Http01Handler, WELL_KNOWN_PATH};

cfg_feature! {
    #![feature = "quinn"]
    use salvo_core::conn::quinn::QuinnAcceptor;
    use salvo_core::conn::JoinedAcceptor;
    use salvo_core::conn::quinn::QuinnListener;
}

/// ACME TLS-ALPN-01 protocol name.
const ACME_TLS_ALPN_NAME: &[u8] = b"acme-tls/1";

fn configure_contacts(
    builder: certon::acme_issuer::AcmeIssuerBuilder,
    contacts: &[String],
) -> certon::acme_issuer::AcmeIssuerBuilder {
    if contacts.is_empty() {
        return builder;
    }
    let contacts: Vec<_> = contacts
        .iter()
        .map(|contact| {
            let contact = contact.trim();
            if contact
                .get(..7)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mailto:"))
            {
                format!("mailto:{}", &contact[7..])
            } else {
                format!("mailto:{contact}")
            }
        })
        .collect();
    // Certon uses email for account identity, but accepts the complete ACME
    // contact URI list through its account customization callback.
    builder
        .email(contacts[0].strip_prefix("mailto:").unwrap_or(&contacts[0]))
        .new_account_func(Arc::new(move |account| account.contact = contacts.clone()))
}

struct AcmeMaintenance {
    manager: Arc<certon::CertManager>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Drop for AcmeMaintenance {
    fn drop(&mut self) {
        self.manager.cache.stop();
        for task in self
            .tasks
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            task.abort();
        }
    }
}

struct StaticReloadGuard {
    in_flight: Arc<Mutex<HashSet<Arc<str>>>>,
    domain: Arc<str>,
}

impl Drop for StaticReloadGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.domain);
    }
}

struct ManagedResolver {
    resolver: Arc<CertResolver>,
    static_domains: HashSet<Arc<str>>,
    reloading_static: Arc<Mutex<HashSet<Arc<str>>>>,
    // ServerConfig clones (including QUIC) share the same lifecycle owner.
    _maintenance: Arc<AcmeMaintenance>,
}

impl Debug for ManagedResolver {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManagedResolver").finish_non_exhaustive()
    }
}

impl ResolvesServerCert for ManagedResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let static_sni = if self.static_domains.is_empty()
            || hello.alpn().is_some_and(|mut protocols| {
                protocols.next() == Some(ACME_TLS_ALPN_NAME) && protocols.next().is_none()
            }) {
            None
        } else {
            hello.server_name().and_then(|name| {
                let trimmed = name.trim_end_matches('.');
                if trimmed.bytes().all(|b| !b.is_ascii_uppercase()) {
                    self.static_domains.get(trimmed).cloned()
                } else {
                    let lower = trimmed.to_ascii_lowercase();
                    self.static_domains.get(lower.as_str()).cloned()
                }
            })
        };

        if let Some(certified_key) = self.resolver.resolve(hello) {
            return Some(certified_key);
        }

        if let Some(domain) = static_sni
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let inserted = self
                .reloading_static
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(Arc::clone(&domain));
            if inserted {
                let guard = StaticReloadGuard {
                    in_flight: Arc::clone(&self.reloading_static),
                    domain: Arc::clone(&domain),
                };
                let manager = Arc::downgrade(&self._maintenance.manager);
                handle.spawn(async move {
                    let _guard = guard;
                    let Some(manager) = manager.upgrade() else {
                        return;
                    };
                    // Reload only when a persisted certificate already exists in Storage;
                    // domains that failed initial CA issuance remain governed by the
                    // exponential backoff in `retry_missing_certificates`.
                    if matches!(manager.load_certificate(&domain).await, Ok(None)) {
                        return;
                    }
                    let domain_owned = domain.to_string();
                    if let Err(error) = manager.manage(std::slice::from_ref(&domain_owned)).await {
                        tracing::warn!(
                            domain = %domain_owned,
                            error = ?error,
                            "failed to reload evicted static ACME certificate from storage"
                        );
                    }
                });
            }
        }

        None
    }
}

impl AcmeMaintenance {
    fn start(&self, domains: Vec<String>, check_duration: Duration) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.push(certon::start_maintenance(&self.manager));
        if !domains.is_empty() {
            tasks.push(tokio::spawn(retry_missing_certificates(
                Arc::downgrade(&self.manager),
                domains,
                check_duration,
            )));
        }
    }
}

fn checked_interval(check_duration: Duration) -> Duration {
    if check_duration.is_zero()
        || tokio::time::Instant::now()
            .checked_add(check_duration)
            .is_none()
    {
        Duration::from_secs(10 * 60)
    } else {
        check_duration
    }
}

async fn retry_missing_certificates(
    manager: Weak<certon::CertManager>,
    mut domains: Vec<String>,
    check_duration: Duration,
) {
    let mut backoff = Duration::from_secs(5).min(check_duration);
    while !domains.is_empty() {
        tokio::time::sleep(backoff).await;
        let Some(manager) = manager.upgrade() else {
            return;
        };
        let managed = manager.cache.get_managed_certificates().await;
        domains.retain(|domain| {
            !managed.iter().any(|cert| {
                cert.names
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(domain))
            })
        });
        if domains.is_empty() {
            return;
        }
        let mut pending = Vec::new();
        for domain in domains {
            if let Err(error) = manager.manage(std::slice::from_ref(&domain)).await {
                tracing::warn!(
                    %domain,
                    error = ?error,
                    "retrying initial ACME certificate issuance failed"
                );
                tracing::debug!(%domain, "certificate still unavailable after retry");
                pending.push(domain);
            }
        }
        domains = pending;
        backoff = backoff.saturating_mul(2).min(check_duration);
    }
}

pub(crate) use salvo_core::conn::rustls::default_crypto_provider;

/// A wrapper around an underlying listener which implements ACME.
pub struct AcmeListenerBuilder<T> {
    inner: T,
    config_builder: AcmeConfigBuilder,
    check_duration: Duration,
}

impl<T> Debug for AcmeListenerBuilder<T>
where
    T: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcmeListenerBuilder")
            .field("inner", &self.inner)
            .field("config_builder", &self.config_builder)
            .field("check_duration", &self.check_duration)
            .finish()
    }
}

impl<T> AcmeListenerBuilder<T> {
    /// Create `AcmeListenerBuilder`.
    #[inline]
    #[must_use]
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            config_builder: AcmeConfig::builder(),
            check_duration: Duration::from_secs(10 * 60),
        }
    }

    /// Applies a complete public ACME configuration, including custom solvers
    /// and renewal/account settings. It is validated when this listener binds.
    #[must_use]
    pub fn config(mut self, mut config: AcmeConfig) -> Self {
        config.http01_distributed = self.config_builder.http01_distributed;
        config.sync_http01_distributed();
        self.config_builder = config;
        self
    }

    /// Set the remaining lifetime fraction for ordinary renewal.
    /// See [`AcmeConfig::renewal_window_ratio`].
    #[must_use]
    pub fn renewal_window_ratio(mut self, ratio: f64) -> Self {
        self.config_builder = self.config_builder.renewal_window_ratio(ratio);
        self
    }

    /// Set certon's renewal check interval and the maximum initial retry delay.
    /// Defaults to ten minutes. Zero or an overflowing interval uses the default.
    #[must_use]
    pub fn check_duration(mut self, duration: Duration) -> Self {
        self.check_duration = duration;
        self
    }

    /// Sets the directory.
    ///
    /// Defaults to Let's Encrypt production.
    #[inline]
    #[must_use]
    pub fn directory(self, name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            config_builder: self.config_builder.directory(name, url),
            ..self
        }
    }

    /// Deprecated alias for [`Self::directory`].
    ///
    /// The `get_` prefix was misleading: this is a setter, not a getter.
    #[deprecated(since = "0.94.0", note = "use `directory` instead")]
    #[inline]
    #[must_use]
    pub fn get_directory(self, name: impl Into<String>, url: impl Into<String>) -> Self {
        self.directory(name, url)
    }

    /// Sets domains.
    #[inline]
    #[must_use]
    pub fn domains(self, domains: impl Into<Vec<String>>) -> Self {
        Self {
            config_builder: self.config_builder.domains(domains),
            ..self
        }
    }

    /// Add a domain.
    #[inline]
    #[must_use]
    pub fn add_domain(self, domain: impl Into<String>) -> Self {
        Self {
            config_builder: self.config_builder.add_domain(domain),
            ..self
        }
    }

    /// Add contact emails for the ACME account.
    #[inline]
    #[must_use]
    pub fn contacts(self, contacts: impl Into<Vec<String>>) -> Self {
        Self {
            config_builder: self.config_builder.contacts(contacts.into()),
            ..self
        }
    }

    /// Add a contact email for the ACME account.
    #[inline]
    #[must_use]
    pub fn add_contact(self, contact: impl Into<String>) -> Self {
        Self {
            config_builder: self.config_builder.add_contact(contact.into()),
            ..self
        }
    }

    /// Create a handler for HTTP-01 challenge.
    ///
    /// Serve `router` on port 80 before awaiting this listener's bind. Initial
    /// certificate issuance waits for the CA to read that challenge route.
    #[must_use]
    pub fn http01_challenge(self, router: &mut Router) -> Self {
        let config_builder = self.config_builder.http01_challenge();
        if let Some(keys_for_http01) = &config_builder.keys_for_http01 {
            let handler = Http01Handler {
                keys: keys_for_http01.clone(),
                distributed: config_builder.http01_distributed.clone(),
            };
            router.routers.insert(
                0,
                Router::with_path(format!("{WELL_KNOWN_PATH}/{{token}}")).goal(handler),
            );
        } else {
            // `AcmeConfigBuilder::http01_challenge()` always populates
            // `keys_for_http01`, so this branch is an internal invariant violation
            // rather than a user-triggerable error.
            unreachable!("`http01_challenge()` must populate `keys_for_http01`");
        }
        Self {
            config_builder,
            ..self
        }
    }

    /// Create a handler for TLS-ALPN-01 challenge.
    #[inline]
    #[must_use]
    pub fn tls_alpn01_challenge(self) -> Self {
        Self {
            config_builder: self.config_builder.tls_alpn01_challenge(),
            ..self
        }
    }

    /// Configure DNS-01 challenge with a custom solver.
    #[inline]
    #[must_use]
    pub fn dns01_challenge(self, solver: Arc<dyn Solver>) -> Self {
        Self {
            config_builder: self.config_builder.dns01_challenge(solver),
            ..self
        }
    }

    /// Sets the cache path for persisting ACME accounts, certificates, private keys, and locks.
    ///
    /// This option is optional: without a cache path or custom [`storage`](Self::storage),
    /// obtained certificates and account keys live only in memory and must be re-issued on
    /// restart.
    ///
    /// # Access Boundary & Deployment Verification
    ///
    /// When set, `salvo-acme` uses [`certon::FileStorage`] at `path`. Prepare and verify four
    /// boundaries in production deployments (never use `/tmp`, `%TEMP%`, or an untrusted tree):
    ///
    /// 1. **Service account & root ACL/mode**: On Unix, create `path` owned by the service account
    ///    with mode `0700` beneath non-world-writable ancestors. On Windows, configure a protected
    ///    inheritable DACL before startup:
    ///
    ///    ```text
    ///    icacls <dir> /inheritance:r /grant:r ^
    ///      "<ServiceAccount>:(OI)(CI)F" "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F"
    ///    ```
    ///
    /// 2. **Subdirectory inheritance**: Verify newly created `certificates/`, `acme/`, and `locks/`
    ///    subdirectories carry `0700` on Unix or inherit the `(OI)(CI)` DACL on Windows with
    ///    `BUILTIN\Users`, `Authenticated Users`, and `Everyone` absent.
    /// 3. **Temporary staging files**: Atomic key writes stage `.certon-write-*.tmp` files in the
    ///    destination directory (`0600` on Unix; inherited `(OI)(CI)` DACL on Windows) prior to
    ///    rename.
    /// 4. **Post-rotation two-account check**: After initial issuance and after renewal/rotation
    ///    replaces `.key` via atomic rename, verify the **service account** can read and rotate
    ///    keys while an **unrelated ordinary account** cannot traverse `path` or read `.key` or
    ///    `.certon-write-*.tmp` files.
    #[inline]
    #[must_use]
    pub fn cache_path(self, path: impl Into<PathBuf>) -> Self {
        Self {
            config_builder: self.config_builder.cache_path(path),
            ..self
        }
    }

    /// Sets the maximum number of certificates retained in the in-memory
    /// [`CertCache`](crate::CertCache).
    ///
    /// Defaults to `0` (unlimited in-memory capacity); passing `0` explicitly also disables
    /// eviction limits.
    ///
    /// Capacity eviction applies only to the in-memory `CertCache` (using Clock second-chance
    /// eviction over On-Demand TLS certificates) and never deletes persisted certificates or keys
    /// in [`Storage`]. Pre-configured static `domains` are protected from capacity-induced service
    /// loss: when `capacity > 0`, `salvo-acme` raises the effective cache capacity floor to at
    /// least `unique_static_domains` (or `unique_static_domains + 1` when `on_demand` is enabled
    /// so On-Demand admissions never evict static domains). Total cached entries may therefore
    /// exceed `capacity` when pre-configured static `domains` (or manually imported unmanaged
    /// `managed = false` certificates) exceed `capacity`. See
    /// [`AcmeConfigBuilder::cache_capacity`] for details.
    #[inline]
    #[must_use]
    pub fn cache_capacity(self, capacity: usize) -> Self {
        Self {
            config_builder: self.config_builder.cache_capacity(capacity),
            ..self
        }
    }

    /// Sets the key type for certificate private keys.
    ///
    /// `EcdsaP256` is the default and recommended key type for newly generated
    /// certificates. RSA variants are available for compatibility, but must be
    /// selected explicitly.
    ///
    /// Available types: `EcdsaP256` (default), `EcdsaP384`, `EcdsaP521`,
    /// `Rsa2048`, `Rsa4096`, `Rsa8192`, `Ed25519`.
    #[inline]
    #[must_use]
    pub fn key_type(self, key_type: KeyType) -> Self {
        Self {
            config_builder: self.config_builder.key_type(key_type),
            ..self
        }
    }

    /// Sets the OCSP stapling configuration.
    #[inline]
    #[must_use]
    pub fn ocsp(self, ocsp: OcspConfig) -> Self {
        Self {
            config_builder: self.config_builder.ocsp(ocsp),
            ..self
        }
    }

    /// Configures on-demand TLS.
    #[inline]
    #[must_use]
    pub fn on_demand(self, on_demand: Arc<OnDemandConfig>) -> Self {
        Self {
            config_builder: self.config_builder.on_demand(on_demand),
            ..self
        }
    }

    /// Configures ZeroSSL as an additional issuer.
    #[inline]
    #[must_use]
    pub fn zerossl_api_key(self, api_key: impl Into<String>) -> Self {
        Self {
            config_builder: self.config_builder.zerossl_api_key(api_key),
            ..self
        }
    }

    /// Adds a custom certificate issuer.
    #[must_use]
    pub fn add_issuer(self, issuer: Arc<dyn certon::CertIssuer>) -> Self {
        Self {
            config_builder: self.config_builder.add_issuer(issuer),
            ..self
        }
    }

    /// Sets a custom persistent storage backend.
    #[inline]
    #[must_use]
    pub fn storage(self, storage: Arc<dyn Storage>) -> Self {
        Self {
            config_builder: self.config_builder.storage(storage),
            ..self
        }
    }

    cfg_feature! {
        #![feature = "quinn"]
        /// Enable HTTP/3 using quinn.
        pub fn quinn<A>(self, local_addr: A) -> AcmeQuinnListener<T, A>
        where
            A: std::net::ToSocketAddrs + Send,
        {
            AcmeQuinnListener::new(self, local_addr)
        }
    }

    /// Build a certon CertManager from our AcmeConfig.
    async fn build_certon_manager(
        config: &AcmeConfig,
        cache: Arc<certon::CertCache>,
        cert_resolver: Arc<CertResolver>,
    ) -> CoreResult<certon::CertManager> {
        // Determine storage backend.
        let storage: Arc<dyn Storage> = if let Some(ref s) = config.storage {
            s.clone()
        } else if let Some(ref path) = config.cache_path {
            Arc::new(FileStorage::new(path))
        } else {
            Arc::new(super::memory_storage::MemoryStorage::default())
        };
        config.sync_http01_distributed_with_storage(Some(storage.clone()));

        // Build the ACME issuer via builder pattern.
        let mut acme_builder = configure_contacts(
            AcmeIssuer::builder()
                .ca(&config.directory_url)
                .agreed(config.agree_to_tos)
                .storage(storage.clone()),
            &config.contacts,
        );

        // Configure challenge solver based on challenge type.
        match config.challenge_type {
            ChallengeType::Http01 => {
                let solver = config.http01_solver.clone().unwrap_or_else(|| {
                    Arc::new(super::solvers::TrackedSolver(Arc::new(
                        super::solvers::Http01Solver {
                            keys: config.keys_for_http01.clone().expect("HTTP-01 map exists"),
                        },
                    )))
                });
                acme_builder = acme_builder
                    .disable_tlsalpn_challenge(true)
                    .http01_solver(solver);
            }
            ChallengeType::TlsAlpn01 => {
                let solver = config.tls_alpn01_solver.clone().unwrap_or_else(|| {
                    Arc::new(super::solvers::TrackedSolver(Arc::new(
                        super::solvers::TlsAlpn01Solver {
                            resolver: cert_resolver,
                        },
                    )))
                });
                acme_builder = acme_builder
                    .disable_http_challenge(true)
                    .tlsalpn01_solver(solver);
            }
            ChallengeType::Dns01 => {
                acme_builder = acme_builder
                    .disable_http_challenge(true)
                    .disable_tlsalpn_challenge(true);
                if let Some(ref solver) = config.dns01_solver {
                    acme_builder = acme_builder.dns01_solver(solver.clone());
                }
            }
        }

        let acme_issuer = acme_builder.build();

        let mut issuers: Vec<Arc<dyn certon::CertIssuer>> = Vec::new();

        // Add custom issuers first.
        if let Some(ref custom_issuers) = config.issuers {
            issuers.extend(custom_issuers.iter().cloned());
        }

        // Add ZeroSSL issuer if configured.
        if let Some(ref api_key) = config.zerossl_api_key {
            match ZeroSslIssuer::builder()
                .api_key(api_key)
                .storage(storage.clone())
                .build()
                .await
            {
                Ok(zerossl) => {
                    issuers.push(Arc::new(zerossl));
                }
                Err(e) => {
                    tracing::warn!(error = ?e, "failed to initialize ZeroSSL issuer; skipping");
                }
            }
        }

        // Add the default ACME issuer.
        issuers.push(Arc::new(super::solvers::AcmeIssuer(acme_issuer)));

        let effective_capacity = config.effective_cache_capacity();
        let mut certon_builder = certon::CertManager::builder()
            .storage(storage)
            .cache(cache)
            .cache_capacity(effective_capacity)
            .issuers(issuers)
            .renewal_window_ratio(config.renewal_window_ratio)
            .key_type(config.key_type)
            .ocsp(config.ocsp.clone());

        if let Some(ref on_demand) = config.on_demand {
            certon_builder = certon_builder.on_demand(on_demand.clone());
        }

        Ok(certon_builder.build())
    }

    /// Build the rustls ServerConfig backed by certon's CertResolver.
    async fn build_server_config(
        config: &AcmeConfig,
        check_duration: Duration,
    ) -> CoreResult<(ServerConfig, Arc<AcmeMaintenance>)> {
        // Build the cert resolver backed by certon's cache.
        let effective_capacity = config.effective_cache_capacity();
        let cache = certon::CertCache::new(certon::CacheOptions {
            renew_check_interval: check_duration,
            capacity: effective_capacity,
            ..Default::default()
        });
        let manager_slot: Arc<OnceLock<Weak<certon::CertManager>>> = Arc::new(OnceLock::new());
        let cert_resolver = if let Some(ref on_demand) = config.on_demand {
            let configured = if on_demand.obtain_func.is_some() {
                on_demand.clone()
            } else {
                let slot = manager_slot.clone();
                Arc::new(OnDemandConfig {
                    decision_func: on_demand.decision_func.clone(),
                    host_allowlist: on_demand.host_allowlist.clone(),
                    rate_limit: on_demand.rate_limit.clone(),
                    obtain_func: Some(Arc::new(move |domain| {
                        let manager = slot.get().and_then(Weak::upgrade);
                        Box::pin(async move {
                            let manager = manager.ok_or_else(|| {
                                certon::Error::Config("ACME listener has stopped".into())
                            })?;
                            manager.obtain(&domain).await?;
                            Ok(())
                        })
                    })),
                })
            };
            CertResolver::with_on_demand(cache.clone(), configured)
        } else {
            CertResolver::new(cache.clone())
        };
        let cert_resolver = Arc::new(cert_resolver);
        let certon_manager =
            Arc::new(Self::build_certon_manager(config, cache, cert_resolver.clone()).await?);
        let _ = manager_slot.set(Arc::downgrade(&certon_manager));
        let maintenance = Arc::new(AcmeMaintenance {
            manager: certon_manager,
            tasks: Mutex::new(Vec::new()),
        });
        let static_domains = if !config.domains.is_empty() {
            config
                .domains
                .iter()
                .map(|domain| domain.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|domain| !domain.is_empty())
                .map(Arc::<str>::from)
                .collect()
        } else {
            HashSet::new()
        };

        let mut server_config = ServerConfig::builder_with_provider(default_crypto_provider())
            .with_safe_default_protocol_versions()
            .map_err(salvo_core::Error::other)?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(ManagedResolver {
                resolver: cert_resolver,
                static_domains,
                reloading_static: Arc::new(Mutex::new(HashSet::new())),
                _maintenance: maintenance.clone(),
            }));

        server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        if config.challenge_type == ChallengeType::TlsAlpn01 {
            server_config
                .alpn_protocols
                .push(ACME_TLS_ALPN_NAME.to_vec());
        }

        Ok((server_config, maintenance))
    }
}

impl<T> Listener for AcmeListenerBuilder<T>
where
    T: Listener + Send + 'static,
    T::Acceptor: Send + 'static,
    <T::Acceptor as Acceptor>::Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Acceptor = AcmeAcceptor<T::Acceptor>;

    async fn try_bind(self) -> CoreResult<Self::Acceptor> {
        let Self {
            inner,
            config_builder,
            check_duration,
        } = self;

        let acme_config = config_builder.build()?;
        let mut inner = inner.try_bind().await?;
        let check_duration = checked_interval(check_duration);
        let (server_config, maintenance) =
            Self::build_server_config(&acme_config, check_duration).await?;
        let certon_manager = &maintenance.manager;
        let server_config = Arc::new(server_config);
        let tls_acceptor = TlsAcceptor::from(server_config.clone());

        let mut unique_domains: Vec<String> = Vec::with_capacity(acme_config.domains.len());
        for domain in &acme_config.domains {
            if !unique_domains
                .iter()
                .any(|seen| seen.eq_ignore_ascii_case(domain))
            {
                unique_domains.push(domain.clone());
            }
        }

        // Certificate issuance remains synchronous. While the CA validates a
        // TLS-ALPN-01 challenge, complete handshakes on the bound listener using
        // the same resolver that will serve renewals after startup.
        let missing;
        {
            let mut handshakes = tokio::task::JoinSet::new();
            let mut accept_retry_at = None;
            let management = async {
                let mut failed = Vec::new();
                for domain in &unique_domains {
                    if let Err(error) = certon_manager.manage(std::slice::from_ref(domain)).await {
                        tracing::warn!(
                            %domain,
                            error = ?error,
                            "certificate unavailable after initial management"
                        );
                        failed.push(domain.clone());
                    }
                }
                failed
            };
            tokio::pin!(management);
            loop {
                tokio::select! {
                    failed = &mut management => {
                        missing = failed;
                        break;
                    }
                    accepted = async {
                        if let Some(deadline) = accept_retry_at {
                            tokio::time::sleep_until(deadline).await;
                        }
                        inner.accept(None).await
                    }, if acme_config.challenge_type == ChallengeType::TlsAlpn01 && handshakes.len() < 64 => {
                        let accepted = match accepted {
                            Ok(accepted) => accepted,
                            Err(error) => {
                                tracing::error!(error = ?error, "accept connection failed during initial certificate management");
                                // Match the server's accept-error backoff. Keep the
                                // delay in this select branch so certificate loading
                                // or issuance can still finish while accept waits.
                                accept_retry_at = Some(tokio::time::Instant::now() + Duration::from_millis(10));
                                continue;
                            }
                        };
                        accept_retry_at = None;
                        let tls_acceptor = tls_acceptor.clone();
                        handshakes.spawn(async move {
                            let _ = tokio::time::timeout(Duration::from_secs(10), tls_acceptor.accept(accepted.stream)).await;
                        });
                    }
                    Some(_) = handshakes.join_next(), if !handshakes.is_empty() => {}
                }
            }
            handshakes.abort_all();
            while handshakes.join_next().await.is_some() {}
        }

        maintenance.start(missing, check_duration);

        let acceptor = AcmeAcceptor::new(
            acme_config,
            server_config,
            inner,
            tls_acceptor,
            #[cfg(test)]
            maintenance,
        );
        Ok(acceptor)
    }
}

cfg_feature! {
    #![feature = "quinn"]
    /// A wrapper around an underlying listener which implements ACME and Quinn.
    pub struct AcmeQuinnListener<T, A> {
        acme: AcmeListenerBuilder<T>,
        local_addr: A,
    }

    impl<T: Debug, A: Debug> Debug for AcmeQuinnListener<T, A> {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            f.debug_struct("AcmeQuinnListener")
                .field("acme", &self.acme)
                .field("local_addr", &self.local_addr)
                .finish()
        }
    }

    impl<T, A> AcmeQuinnListener<T, A>
    where
        A: std::net::ToSocketAddrs + Send,
    {
        /// Create `AcmeQuinnListener`.
        pub fn new(acme: AcmeListenerBuilder<T>, local_addr: A) -> Self {
            Self { acme, local_addr }
        }
    }

    impl<T, A> Listener for AcmeQuinnListener<T, A>
    where
        T: Listener + Send + 'static,
        T::Acceptor: Send + Unpin + 'static,
        <T::Acceptor as Acceptor>::Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        A: std::net::ToSocketAddrs + Send + 'static,
    {
        type Acceptor = JoinedAcceptor<AcmeAcceptor<T::Acceptor>, QuinnAcceptor>;

        async fn try_bind(self) -> CoreResult<Self::Acceptor> {
            let Self { acme, local_addr } = self;
            let a = acme.try_bind().await?;

            let mut crypto = a.server_config.as_ref().clone();
            crypto.alpn_protocols = vec![b"h3-29".to_vec(), b"h3-28".to_vec(), b"h3-27".to_vec(), b"h3".to_vec()];
            let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(crypto).map_err(salvo_core::Error::other)?;
            let config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
            let b = QuinnListener::new(config, local_addr).try_bind().await?;
            Ok(JoinedAcceptor::new(a, b))
        }
    }
}

/// Acceptor for ACME.
pub struct AcmeAcceptor<T> {
    pub(crate) server_config: Arc<ServerConfig>,
    inner: T,
    holdings: Vec<Holding>,
    tls_acceptor: TlsAcceptor,
    #[cfg(test)]
    maintenance: Arc<AcmeMaintenance>,
}
impl<T> Debug for AcmeAcceptor<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcmeAcceptor")
            .field("server_config", &self.server_config)
            .field("holdings", &self.holdings)
            .finish()
    }
}

impl<T> AcmeAcceptor<T>
where
    T: Acceptor + Send + 'static,
    T::Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    fn new(
        _config: AcmeConfig,
        server_config: Arc<ServerConfig>,
        inner: T,
        tls_acceptor: TlsAcceptor,
        #[cfg(test)] maintenance: Arc<AcmeMaintenance>,
    ) -> Self {
        let holdings = inner
            .holdings()
            .iter()
            .map(|h| {
                let mut versions = h.http_versions.clone();
                if !versions.contains(&Version::HTTP_11) {
                    versions.push(Version::HTTP_11);
                }
                if !versions.contains(&Version::HTTP_2) {
                    versions.push(Version::HTTP_2);
                }
                Holding {
                    local_addr: h.local_addr.clone(),
                    http_versions: versions,
                    http_scheme: Scheme::HTTPS,
                }
            })
            .collect();

        Self {
            server_config,
            inner,
            holdings,
            tls_acceptor,
            #[cfg(test)]
            maintenance,
        }
    }

    /// Returns the config of this acceptor.
    pub fn server_config(&self) -> Arc<ServerConfig> {
        self.server_config.clone()
    }

    /// Convert this `AcmeAcceptor` into a boxed `DynTcpAcceptor`.
    pub fn into_boxed(self) -> Box<dyn DynTcpAcceptor> {
        Box::new(ToDynTcpAcceptor(self))
    }
}

impl<T> Acceptor for AcmeAcceptor<T>
where
    T: Acceptor + Send + 'static,
    <T as Acceptor>::Stream: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    type Coupler = TcpCoupler<Self::Stream>;
    type Stream = HandshakeStream<TlsStream<T::Stream>>;

    #[inline]
    fn holdings(&self) -> &[Holding] {
        &self.holdings
    }

    #[inline]
    async fn accept(
        &mut self,
        fuse_policy: Option<ArcFusePolicy>,
    ) -> IoResult<Accepted<Self::Coupler, Self::Stream>> {
        let Accepted {
            coupler: _,
            stream,
            fuse_config,
            conn_ctrl,
            local_addr,
            remote_addr,
            ..
        } = self.inner.accept(fuse_policy).await?;
        Ok(Accepted {
            coupler: TcpCoupler::new(),
            stream: salvo_core::conn::rustls::accept_tls(
                self.tls_acceptor.accept(stream),
                fuse_config,
                conn_ctrl.clone(),
            ),
            fuse_config,
            conn_ctrl,
            local_addr,
            remote_addr,
            http_scheme: Scheme::HTTPS,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_contacts_are_separate_normalized_uris() {
        let issuer = configure_contacts(
            AcmeIssuer::builder().storage(Arc::new(
                super::super::memory_storage::MemoryStorage::default(),
            )),
            &[
                " first@example.com ".into(),
                "MAILTO:second@example.com".into(),
                "mailto:third@example.com".into(),
            ],
        )
        .build();
        assert_eq!(issuer.email, "first@example.com");
        let mut account = certon::account::new_account(&issuer.email, KeyType::EcdsaP256).unwrap();
        issuer.new_account_func.unwrap()(&mut account);
        assert_eq!(
            account.contact,
            [
                "mailto:first@example.com",
                "mailto:second@example.com",
                "mailto:third@example.com"
            ]
        );
    }

    #[test]
    fn renewal_and_initial_retries_share_a_usable_interval() {
        let default = Duration::from_secs(600);
        assert_eq!(checked_interval(Duration::ZERO), default);
        assert_eq!(checked_interval(Duration::MAX), default);
        assert_eq!(
            checked_interval(Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }

    mod cache_capacity_tests {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use rcgen::{
            BasicConstraints, CertificateParams, CertificateSigningRequestParams, CertifiedIssuer,
            IsCa, KeyPair,
        };
        use salvo_core::conn::tcp::TcpListener;
        use tokio_rustls::TlsConnector;
        use tokio_rustls::rustls::pki_types::ServerName;
        use tokio_rustls::rustls::{ClientConfig, RootCertStore};

        use super::*;
        use crate::AcmeListener;

        struct CountingIssuer {
            ca: CertifiedIssuer<'static, KeyPair>,
            calls: AtomicUsize,
            issued_domains: Mutex<Vec<String>>,
        }

        impl CountingIssuer {
            fn new() -> Arc<Self> {
                let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
                params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
                Arc::new(Self {
                    ca: CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap(),
                    calls: AtomicUsize::new(0),
                    issued_domains: Mutex::new(Vec::new()),
                })
            }

            fn client_connector(&self) -> TlsConnector {
                let mut roots = RootCertStore::empty();
                roots.add(self.ca.der().clone()).unwrap();
                let client_cfg = ClientConfig::builder_with_provider(default_crypto_provider())
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                TlsConnector::from(Arc::new(client_cfg))
            }
        }

        #[salvo_core::async_trait]
        impl certon::CertIssuer for CountingIssuer {
            async fn issue(
                &self,
                csr: &[u8],
                domains: &[String],
            ) -> certon::Result<certon::IssuedCertificate> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.issued_domains
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(domains.iter().cloned());
                let request =
                    CertificateSigningRequestParams::from_der(&csr.to_vec().into()).unwrap();
                let cert = request.signed_by(&self.ca).unwrap();
                Ok(certon::IssuedCertificate {
                    certificate_pem: format!("{}{}", cert.pem(), self.ca.pem()).into_bytes(),
                    private_key_pem: Vec::new(),
                    metadata: serde_json::json!({}),
                })
            }

            fn issuer_key(&self) -> String {
                "cache-capacity-unit-ca".to_owned()
            }
        }

        async fn duplex_handshake_once(
            acceptor: &TlsAcceptor,
            connector: &TlsConnector,
            sni: &str,
        ) -> bool {
            let (server_io, client_io) = tokio::io::duplex(16 * 1024);
            let sni_name = ServerName::try_from(sni.to_owned()).unwrap();
            let (srv_res, cli_res) = tokio::join!(
                acceptor.accept(server_io),
                connector.connect(sni_name, client_io)
            );
            srv_res.is_ok() && cli_res.is_ok()
        }

        async fn duplex_handshake_until_ready(
            acceptor: &TlsAcceptor,
            connector: &TlsConnector,
            sni: &str,
        ) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if duplex_handshake_once(acceptor, connector, sni).await {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        }

        fn signed_unmanaged_pem(
            ca: &CertifiedIssuer<'static, KeyPair>,
            domain: &str,
        ) -> (Vec<u8>, Vec<u8>) {
            let leaf_key = KeyPair::generate().unwrap();
            let params = CertificateParams::new(vec![domain.to_owned()]).unwrap();
            let leaf = params.signed_by(&leaf_key, ca).unwrap();
            let cert_pem = format!("{}{}", leaf.pem(), ca.pem()).into_bytes();
            let key_pem = leaf_key.serialize_pem().into_bytes();
            (cert_pem, key_pem)
        }

        #[tokio::test]
        async fn default_and_explicit_zero_cache_capacity_do_not_evict() {
            let _ = default_crypto_provider().as_ref().clone().install_default();

            for explicit_zero in [false, true] {
                let issuer = CountingIssuer::new();
                let connector = issuer.client_connector();
                let mut listener = TcpListener::new("127.0.0.1:0")
                    .acme()
                    .directory("local", "http://127.0.0.1:1/directory")
                    .add_domain("static.example.com")
                    .add_issuer(issuer.clone())
                    .ocsp(OcspConfig {
                        disable_stapling: true,
                        ..Default::default()
                    })
                    .on_demand(Arc::new(OnDemandConfig {
                        decision_func: Some(Arc::new(|name| name.ends_with(".od.example.com"))),
                        host_allowlist: None,
                        rate_limit: None,
                        obtain_func: None,
                    }));
                if explicit_zero {
                    listener = listener.cache_capacity(4).cache_capacity(0);
                }

                let acme_config = listener.config_builder.build().unwrap();
                assert_eq!(acme_config.cache_capacity, 0);

                let (server_config, maintenance) =
                    AcmeListenerBuilder::<TcpListener<&str>>::build_server_config(
                        &acme_config,
                        Duration::from_secs(600),
                    )
                    .await
                    .unwrap();
                maintenance
                    .manager
                    .manage(&acme_config.domains)
                    .await
                    .unwrap();
                let tls_acceptor = TlsAcceptor::from(Arc::new(server_config));

                for idx in 0..5 {
                    let domain = format!("tenant-{idx}.od.example.com");
                    duplex_handshake_until_ready(&tls_acceptor, &connector, &domain).await;
                }

                assert_eq!(issuer.calls.load(Ordering::SeqCst), 6);
                assert_eq!(maintenance.manager.cache.count().await, 6);
                assert!(
                    maintenance
                        .manager
                        .cache
                        .get_by_name("static.example.com")
                        .await
                        .is_some()
                );
                for idx in 0..5 {
                    let domain = format!("tenant-{idx}.od.example.com");
                    assert!(
                        maintenance
                            .manager
                            .cache
                            .get_by_name(&domain)
                            .await
                            .is_some(),
                        "expected {domain} to stay cached when explicit_zero={explicit_zero}"
                    );
                }
            }
        }

        #[tokio::test]
        async fn review_two_domains() {
            let _ = default_crypto_provider().as_ref().clone().install_default();
            let issuer = CountingIssuer::new();
            let connector = issuer.client_connector();
            let storage_dir = tempfile::tempdir().unwrap();
            let cfg = AcmeConfig::builder()
                .directory("local", "http://127.0.0.1:1/directory")
                .cache_path(storage_dir.path())
                .cache_capacity(1)
                .add_domain("one.example.com")
                .add_domain("two.example.com")
                .add_issuer(issuer.clone())
                .agree_to_tos(false)
                .ocsp(OcspConfig {
                    disable_stapling: true,
                    ..Default::default()
                })
                .build()
                .unwrap();
            let (server, maintenance) =
                AcmeListenerBuilder::<TcpListener<&str>>::build_server_config(
                    &cfg,
                    Duration::from_secs(600),
                )
                .await
                .unwrap();
            maintenance.manager.manage(&cfg.domains).await.unwrap();
            let tls = TlsAcceptor::from(Arc::new(server));
            let a = duplex_handshake_once(&tls, &connector, "one.example.com").await;
            let b = duplex_handshake_once(&tls, &connector, "two.example.com").await;
            assert!(a && b, "one={a} two={b}");
        }

        #[tokio::test]
        async fn full_cache_evicts_unreferenced_on_demand_and_reloads_from_storage() {
            let _ = default_crypto_provider().as_ref().clone().install_default();

            let issuer = CountingIssuer::new();
            let connector = issuer.client_connector();
            let storage_dir = tempfile::tempdir().unwrap();

            let acme_config = AcmeConfig::builder()
                .directory("local", "http://127.0.0.1:1/directory")
                .cache_path(storage_dir.path())
                .cache_capacity(3)
                .add_domain("static.example.com")
                .add_issuer(issuer.clone())
                .agree_to_tos(false)
                .ocsp(OcspConfig {
                    disable_stapling: true,
                    ..Default::default()
                })
                .on_demand(Arc::new(OnDemandConfig {
                    decision_func: Some(Arc::new(|name| name.ends_with(".od.example.com"))),
                    host_allowlist: None,
                    rate_limit: None,
                    obtain_func: None,
                }))
                .build()
                .unwrap();
            assert_eq!(acme_config.cache_capacity, 3);

            let (server_config, maintenance) =
                AcmeListenerBuilder::<TcpListener<&str>>::build_server_config(
                    &acme_config,
                    Duration::from_secs(600),
                )
                .await
                .unwrap();
            maintenance
                .manager
                .manage(&acme_config.domains)
                .await
                .unwrap();
            let tls_acceptor = TlsAcceptor::from(Arc::new(server_config));

            // Trigger On-Demand admission for `od1` and `od2` without an extra post-cache
            // handshake on `od2`, so both enter the cache with `referenced == false`.
            let _ = duplex_handshake_once(&tls_acceptor, &connector, "od1.od.example.com").await;
            let _ = duplex_handshake_once(&tls_acceptor, &connector, "od2.od.example.com").await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while maintenance
                    .manager
                    .cache
                    .get_by_name("od1.od.example.com")
                    .await
                    .is_none()
                    || maintenance
                        .manager
                        .cache
                        .get_by_name("od2.od.example.com")
                        .await
                        .is_none()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(maintenance.manager.cache.count().await, 3);
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 3);

            // Reference ONLY `od1` on the TLS handshake path so Clock second-chance preserves
            // `od1` and evicts unreferenced `od2` (while leaving `static.example.com` protected
            // even without referencing `static.example.com`).
            assert!(duplex_handshake_once(&tls_acceptor, &connector, "od1.od.example.com").await);

            // Obtain `od3` when cache capacity (3) is already full.
            duplex_handshake_until_ready(&tls_acceptor, &connector, "od3.od.example.com").await;
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 4);
            assert_eq!(maintenance.manager.cache.count().await, 3);
            assert!(
                maintenance
                    .manager
                    .cache
                    .get_by_name("static.example.com")
                    .await
                    .is_some(),
                "statically managed domain must survive On-Demand eviction"
            );
            assert!(
                maintenance
                    .manager
                    .cache
                    .get_by_name("od1.od.example.com")
                    .await
                    .is_some(),
                "referenced On-Demand domain must get Clock second chance"
            );
            assert!(
                maintenance
                    .manager
                    .cache
                    .get_by_name("od2.od.example.com")
                    .await
                    .is_none(),
                "unreferenced On-Demand domain must be evicted from in-memory cache"
            );
            assert!(
                maintenance
                    .manager
                    .cache
                    .get_by_name("od3.od.example.com")
                    .await
                    .is_some()
            );

            // Persisted FileStorage assets for evicted `od2` remain intact and reload into cache
            // on demand without calling the issuer CA again.
            maintenance
                .manager
                .obtain("od2.od.example.com")
                .await
                .unwrap();
            assert_eq!(
                issuer.calls.load(Ordering::SeqCst),
                4,
                "evicted certificate must reload from persistent storage without CA re-issuance"
            );
            assert_eq!(maintenance.manager.cache.count().await, 3);
            assert!(
                maintenance
                    .manager
                    .cache
                    .get_by_name("static.example.com")
                    .await
                    .is_some()
            );
            assert!(
                maintenance
                    .manager
                    .cache
                    .get_by_name("od2.od.example.com")
                    .await
                    .is_some()
            );
            assert!(duplex_handshake_once(&tls_acceptor, &connector, "od2.od.example.com").await);
        }

        #[tokio::test]
        async fn all_protected_unmanaged_certificates_can_exceed_capacity_and_still_serve_on_demand()
         {
            let _ = default_crypto_provider().as_ref().clone().install_default();

            let issuer = CountingIssuer::new();
            let connector = issuer.client_connector();

            let acme_config = TcpListener::new("127.0.0.1:0")
                .acme()
                .directory("local", "http://127.0.0.1:1/directory")
                .cache_capacity(2)
                .add_domain("bootstrap.example.com")
                .add_issuer(issuer.clone())
                .ocsp(OcspConfig {
                    disable_stapling: true,
                    ..Default::default()
                })
                .on_demand(Arc::new(OnDemandConfig {
                    decision_func: Some(Arc::new(|name| name.ends_with(".od.example.com"))),
                    host_allowlist: None,
                    rate_limit: None,
                    obtain_func: None,
                }))
                .config_builder
                .build()
                .unwrap();
            assert_eq!(acme_config.cache_capacity, 2);

            let (server_config, maintenance) =
                AcmeListenerBuilder::<TcpListener<&str>>::build_server_config(
                    &acme_config,
                    Duration::from_secs(600),
                )
                .await
                .unwrap();
            let cache = &maintenance.manager.cache;
            let tls_acceptor = TlsAcceptor::from(Arc::new(server_config));

            // Populate the cache exclusively with 3 protected unmanaged static certificates
            // (exceeding `cache_capacity == 2` with zero managed entries).
            for host in [
                "p1.protected.example.com",
                "p2.protected.example.com",
                "p3.protected.example.com",
            ] {
                let (cert_pem, key_pem) = signed_unmanaged_pem(&issuer.ca, host);
                cache
                    .cache_unmanaged_pem(&cert_pem, &key_pem, vec!["static".to_owned()])
                    .await
                    .unwrap();
            }

            assert_eq!(
                cache.count().await,
                3,
                "protected unmanaged certificates are never evicted and may exceed cache_capacity(2)"
            );
            assert!(cache.get_managed_certificates().await.is_empty());
            for host in [
                "p1.protected.example.com",
                "p2.protected.example.com",
                "p3.protected.example.com",
            ] {
                assert!(
                    duplex_handshake_once(&tls_acceptor, &connector, host).await,
                    "protected certificate {host} must remain resident and serve TLS immediately"
                );
            }

            // When all 3 resident entries are protected unmanaged certificates (3 >= capacity 2),
            // On-Demand issuance still succeeds by admitting one evictable managed entry (total 4).
            duplex_handshake_until_ready(&tls_acceptor, &connector, "od1.od.example.com").await;
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
            assert_eq!(cache.count().await, 4);
            assert!(cache.get_by_name("od1.od.example.com").await.is_some());

            // A subsequent On-Demand admission evicts `od1` (the single managed entry) while
            // leaving all 3 protected unmanaged certificates untouched.
            duplex_handshake_until_ready(&tls_acceptor, &connector, "od2.od.example.com").await;
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);
            assert_eq!(cache.count().await, 4);
            assert!(cache.get_by_name("od1.od.example.com").await.is_none());
            assert!(cache.get_by_name("od2.od.example.com").await.is_some());
            for host in [
                "p1.protected.example.com",
                "p2.protected.example.com",
                "p3.protected.example.com",
            ] {
                assert!(cache.get_by_name(host).await.is_some());
                assert!(duplex_handshake_once(&tls_acceptor, &connector, host).await);
            }
        }

        #[tokio::test]
        async fn static_domains_exceeding_configured_capacity_all_stay_resident_on_first_handshake()
        {
            let _ = default_crypto_provider().as_ref().clone().install_default();

            let issuer = CountingIssuer::new();
            let connector = issuer.client_connector();
            let storage_dir = tempfile::tempdir().unwrap();

            let acceptor = TcpListener::new("127.0.0.1:0")
                .acme()
                .directory("local", "http://127.0.0.1:1/directory")
                .cache_path(storage_dir.path())
                .cache_capacity(1)
                .domains(vec![
                    "s1.example.com".to_owned(),
                    "s2.example.com".to_owned(),
                    "s3.example.com".to_owned(),
                ])
                .add_issuer(issuer.clone())
                .ocsp(OcspConfig {
                    disable_stapling: true,
                    ..Default::default()
                })
                .try_bind()
                .await
                .unwrap();

            assert_eq!(issuer.calls.load(Ordering::SeqCst), 3);
            assert_eq!(
                acceptor
                    .maintenance
                    .tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len(),
                1,
                "startup must not spawn retry_missing_certificates when all static domains succeed"
            );
            // All 3 protected static domains remain resident (exceeding configured capacity 1).
            assert_eq!(acceptor.maintenance.manager.cache.count().await, 3);

            let tls_acceptor = TlsAcceptor::from(acceptor.server_config());
            for host in ["s1.example.com", "s2.example.com", "s3.example.com"] {
                assert!(
                    duplex_handshake_once(&tls_acceptor, &connector, host).await,
                    "pre-configured static domain {host} must succeed on the first TLS handshake"
                );
            }
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 3);

            // Defense-in-depth: if a static certificate is manually removed from CertCache,
            // `ManagedResolver` reloads it from FileStorage without calling the CA again.
            let s1_hash = acceptor
                .maintenance
                .manager
                .cache
                .get_by_name("s1.example.com")
                .await
                .unwrap()
                .hash;
            acceptor.maintenance.manager.cache.remove(&s1_hash).await;
            assert!(
                acceptor
                    .maintenance
                    .manager
                    .cache
                    .get_by_name("s1.example.com")
                    .await
                    .is_none()
            );
            duplex_handshake_until_ready(&tls_acceptor, &connector, "s1.example.com").await;
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 3);
            assert_eq!(acceptor.maintenance.manager.cache.count().await, 3);
        }

        #[tokio::test]
        async fn multi_static_domains_with_low_capacity_and_on_demand_preserve_first_handshake() {
            let _ = default_crypto_provider().as_ref().clone().install_default();

            let issuer = CountingIssuer::new();
            let connector = issuer.client_connector();
            let storage_dir = tempfile::tempdir().unwrap();

            let acceptor = TcpListener::new("127.0.0.1:0")
                .acme()
                .directory("local", "http://127.0.0.1:1/directory")
                .cache_path(storage_dir.path())
                .cache_capacity(1)
                .domains(vec![
                    "s1.example.com".to_owned(),
                    "s2.example.com".to_owned(),
                ])
                .add_issuer(issuer.clone())
                .ocsp(OcspConfig {
                    disable_stapling: true,
                    ..Default::default()
                })
                .on_demand(Arc::new(OnDemandConfig {
                    decision_func: Some(Arc::new(|name| name.ends_with(".od.example.com"))),
                    host_allowlist: None,
                    rate_limit: None,
                    obtain_func: None,
                }))
                .try_bind()
                .await
                .unwrap();

            let tls_acceptor = TlsAcceptor::from(acceptor.server_config());
            let cache = &acceptor.maintenance.manager.cache;
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);
            assert_eq!(cache.count().await, 2);

            // Churn through multiple On-Demand domains under configured `cache_capacity(1)`.
            // Effective capacity is `2 static + 1 on-demand = 3`, so On-Demand entries evict
            // earlier On-Demand entries while both static domains stay permanently resident.
            for host in [
                "od1.od.example.com",
                "od2.od.example.com",
                "od3.od.example.com",
            ] {
                duplex_handshake_until_ready(&tls_acceptor, &connector, host).await;
            }
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 5);
            assert_eq!(cache.count().await, 3);
            assert!(cache.get_by_name("od1.od.example.com").await.is_none());
            assert!(cache.get_by_name("od2.od.example.com").await.is_none());
            assert!(cache.get_by_name("od3.od.example.com").await.is_some());

            // Both static domains succeed immediately on their very first TLS handshake.
            assert!(duplex_handshake_once(&tls_acceptor, &connector, "s1.example.com").await);
            assert!(duplex_handshake_once(&tls_acceptor, &connector, "s2.example.com").await);
            assert_eq!(issuer.calls.load(Ordering::SeqCst), 5);
        }

        #[tokio::test]
        async fn retry_missing_certificates_exits_cleanly_when_capacity_evicts_earlier_retried_domain()
         {
            let _ = default_crypto_provider().as_ref().clone().install_default();

            let issuer = CountingIssuer::new();
            let storage_dir = tempfile::tempdir().unwrap();

            let acme_config = AcmeConfig::builder()
                .directory("local", "http://127.0.0.1:1/directory")
                .cache_path(storage_dir.path())
                .cache_capacity(1)
                .domains(vec![
                    "r1.example.com".to_owned(),
                    "r2.example.com".to_owned(),
                ])
                .add_issuer(issuer.clone())
                .agree_to_tos(false)
                .ocsp(OcspConfig {
                    disable_stapling: true,
                    ..Default::default()
                })
                .build()
                .unwrap();

            let (_server_config, maintenance) =
                AcmeListenerBuilder::<TcpListener<&str>>::build_server_config(
                    &acme_config,
                    Duration::from_millis(20),
                )
                .await
                .unwrap();
            // Force raw cache capacity to 1 to exercise eviction during a multi-domain retry batch.
            maintenance
                .manager
                .cache
                .set_options(certon::CacheOptions {
                    capacity: 1,
                    ..Default::default()
                })
                .await;

            // Both `r1` and `r2` succeed during the retry pass, even though `r2` evicts `r1`
            // from the `capacity = 1` cache; the retry loop must finish rather than thrashing.
            tokio::time::timeout(
                Duration::from_secs(5),
                retry_missing_certificates(
                    Arc::downgrade(&maintenance.manager),
                    vec!["r1.example.com".to_owned(), "r2.example.com".to_owned()],
                    Duration::from_millis(20),
                ),
            )
            .await
            .expect("retry_missing_certificates must terminate once each domain succeeds");

            assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);
            assert!(
                maintenance
                    .manager
                    .load_certificate("r1.example.com")
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                maintenance
                    .manager
                    .load_certificate("r2.example.com")
                    .await
                    .unwrap()
                    .is_some()
            );
        }
    }
}
