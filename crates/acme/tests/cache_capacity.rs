//! End-to-end public-API tests for `cache_capacity` wiring across `AcmeConfig` and `AcmeListener`.
#![allow(missing_docs, clippy::unwrap_used)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rcgen::{CertificateParams, CertificateSigningRequestParams, CertifiedIssuer, IsCa, KeyPair};
use salvo_acme::certon::storage::KeyInfo;
use salvo_acme::{
    AcmeConfig, AcmeListener, CertIssuer, FileStorage, IssuedCertificate, OcspConfig,
    OnDemandConfig, Storage,
};
use salvo_core::conn::{Acceptor, Listener};
use salvo_core::prelude::*;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

struct LocalIssuer {
    ca: CertifiedIssuer<'static, KeyPair>,
    calls: AtomicUsize,
}

impl LocalIssuer {
    fn new() -> (Arc<Self>, TlsConnector) {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let client =
            TlsConnector::from(Arc::new(
                ClientConfig::builder_with_provider(
                    salvo_core::conn::rustls::default_crypto_provider(),
                )
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
            ));
        (
            Arc::new(Self {
                ca,
                calls: AtomicUsize::new(0),
            }),
            client,
        )
    }
}

#[salvo_core::async_trait]
impl CertIssuer for LocalIssuer {
    async fn issue(
        &self,
        csr: &[u8],
        _: &[String],
    ) -> salvo_acme::certon::Result<IssuedCertificate> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let request = CertificateSigningRequestParams::from_der(&csr.to_vec().into()).unwrap();
        let certificate = request.signed_by(&self.ca).unwrap();
        Ok(IssuedCertificate {
            certificate_pem: format!("{}{}", certificate.pem(), self.ca.pem()).into_bytes(),
            private_key_pem: Vec::new(),
            metadata: serde_json::json!({}),
        })
    }

    fn issuer_key(&self) -> String {
        "cache-capacity-local".to_owned()
    }
}

/// Wraps [`FileStorage`] so tests can observe persisted certificate reloads after cache eviction.
struct TrackingStorage {
    inner: FileStorage,
    loads: Mutex<HashMap<String, usize>>,
}

impl TrackingStorage {
    fn new(path: &std::path::Path) -> Arc<Self> {
        Arc::new(Self {
            inner: FileStorage::new(path),
            loads: Mutex::new(HashMap::new()),
        })
    }

    fn reset_loads(&self) {
        self.loads.lock().unwrap().clear();
    }

    fn cert_loads_for(&self, domain: &str) -> usize {
        let suffix = format!("/{domain}/{domain}.crt");
        self.loads
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.ends_with(&suffix))
            .map(|(_, count)| *count)
            .sum()
    }
}

#[salvo_core::async_trait]
impl Storage for TrackingStorage {
    async fn store(&self, key: &str, value: &[u8]) -> salvo_acme::certon::Result<()> {
        self.inner.store(key, value).await
    }

    async fn load(&self, key: &str) -> salvo_acme::certon::Result<Vec<u8>> {
        *self
            .loads
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_insert(0) += 1;
        self.inner.load(key).await
    }

    async fn delete(&self, key: &str) -> salvo_acme::certon::Result<()> {
        self.inner.delete(key).await
    }

    async fn exists(&self, key: &str) -> salvo_acme::certon::Result<bool> {
        self.inner.exists(key).await
    }

    async fn list(&self, path: &str, recursive: bool) -> salvo_acme::certon::Result<Vec<String>> {
        self.inner.list(path, recursive).await
    }

    async fn stat(&self, key: &str) -> salvo_acme::certon::Result<KeyInfo> {
        self.inner.stat(key).await
    }

    async fn lock(
        &self,
        name: &str,
    ) -> salvo_acme::certon::Result<salvo_acme::certon::storage::LockToken> {
        self.inner.lock(name).await
    }

    async fn unlock(
        &self,
        name: &str,
        token: &salvo_acme::certon::storage::LockToken,
    ) -> salvo_acme::certon::Result<()> {
        self.inner.unlock(name, token).await
    }
}

#[handler]
async fn ok_handler() -> &'static str {
    "ok"
}

async fn try_tls_handshake(client: &TlsConnector, addr: SocketAddr, sni: &str) -> bool {
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    client
        .connect(ServerName::try_from(sni.to_owned()).unwrap(), tcp)
        .await
        .is_ok()
}

async fn handshake_until_ready(client: &TlsConnector, addr: SocketAddr, sni: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if try_tls_handshake(client, addr, sni).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn listener_default_and_explicit_zero_cache_capacity_keep_all_certificates_resident() {
    let _ = salvo_core::conn::rustls::default_crypto_provider()
        .as_ref()
        .clone()
        .install_default();

    for explicit_zero in [false, true] {
        let (issuer, client) = LocalIssuer::new();
        let dir = tempfile::tempdir().unwrap();
        let storage = TrackingStorage::new(dir.path());

        let acceptor = if explicit_zero {
            TcpListener::new("127.0.0.1:0")
                .acme()
                .directory("local", "http://127.0.0.1:1/directory")
                .storage(storage.clone())
                .cache_capacity(0)
                .add_domain("bootstrap.example")
                .ocsp(OcspConfig {
                    disable_stapling: true,
                    ..Default::default()
                })
                .add_issuer(issuer.clone())
                .on_demand(Arc::new(OnDemandConfig {
                    decision_func: Some(Arc::new(|name| name.ends_with(".od.example"))),
                    host_allowlist: None,
                    rate_limit: None,
                    obtain_func: None,
                }))
                .try_bind()
                .await
                .unwrap()
        } else {
            let cfg = AcmeConfig::builder()
                .directory("local", "http://127.0.0.1:1/directory")
                .storage(storage.clone())
                .add_domain("bootstrap.example")
                .agree_to_tos(false)
                .ocsp(OcspConfig {
                    disable_stapling: true,
                    ..Default::default()
                })
                .add_issuer(issuer.clone())
                .on_demand(Arc::new(OnDemandConfig {
                    decision_func: Some(Arc::new(|name| name.ends_with(".od.example"))),
                    host_allowlist: None,
                    rate_limit: None,
                    obtain_func: None,
                }))
                .build()
                .unwrap();
            TcpListener::new("127.0.0.1:0")
                .acme()
                .config(cfg)
                .try_bind()
                .await
                .unwrap()
        };

        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = tokio::spawn(Server::new(acceptor).serve(Router::new().goal(ok_handler)));

        for host in ["a.od.example", "b.od.example", "c.od.example"] {
            handshake_until_ready(&client, addr, host).await;
        }
        assert_eq!(issuer.calls.load(Ordering::SeqCst), 4);

        // Reset storage load counters: every cached domain must resolve on the first
        // synchronous handshake attempt without hitting storage or the CA again.
        storage.reset_loads();
        for host in [
            "bootstrap.example",
            "a.od.example",
            "b.od.example",
            "c.od.example",
        ] {
            assert!(
                try_tls_handshake(&client, addr, host).await,
                "{host} must resolve immediately from in-memory cache (explicit_zero={explicit_zero})"
            );
            assert_eq!(storage.cert_loads_for(host), 0);
        }
        assert_eq!(issuer.calls.load(Ordering::SeqCst), 4);

        server.abort();
    }
}

#[tokio::test]
async fn listener_bounded_cache_capacity_evicts_on_demand_preserves_static_and_reloads_storage() {
    let _ = salvo_core::conn::rustls::default_crypto_provider()
        .as_ref()
        .clone()
        .install_default();

    let (issuer, client) = LocalIssuer::new();
    let dir = tempfile::tempdir().unwrap();
    let storage = TrackingStorage::new(dir.path());

    let acceptor = TcpListener::new("127.0.0.1:0")
        .acme()
        .directory("local", "http://127.0.0.1:1/directory")
        .storage(storage.clone())
        .cache_capacity(2)
        .add_domain("bootstrap.example")
        .ocsp(OcspConfig {
            disable_stapling: true,
            ..Default::default()
        })
        .add_issuer(issuer.clone())
        .on_demand(Arc::new(OnDemandConfig {
            decision_func: Some(Arc::new(|name| name.ends_with(".od.example"))),
            host_allowlist: None,
            rate_limit: None,
            obtain_func: None,
        }))
        .try_bind()
        .await
        .unwrap();

    let addr = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let server = tokio::spawn(Server::new(acceptor).serve(Router::new().goal(ok_handler)));

    // Fill slot 2 with `first.od.example` (slot 1 holds statically managed `bootstrap.example`).
    handshake_until_ready(&client, addr, "first.od.example").await;
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);

    // With capacity (2) full, requesting `second.od.example` issues on demand and evicts
    // `first.od.example` while protecting statically managed `bootstrap.example`.
    handshake_until_ready(&client, addr, "second.od.example").await;
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 3);

    storage.reset_loads();

    // Both `bootstrap.example` and `second.od.example` are resident in memory (succeed on 1st try).
    assert!(try_tls_handshake(&client, addr, "bootstrap.example").await);
    assert!(try_tls_handshake(&client, addr, "second.od.example").await);
    assert_eq!(storage.cert_loads_for("bootstrap.example"), 0);
    assert_eq!(storage.cert_loads_for("second.od.example"), 0);

    // `first.od.example` was evicted from the in-memory cache when `second.od.example` arrived.
    assert!(
        !try_tls_handshake(&client, addr, "first.od.example").await,
        "evicted On-Demand certificate must miss in-memory cache on synchronous lookup"
    );
    server.abort();

    // Persisted storage was NOT deleted on eviction: a fresh listener sharing the same Storage
    // reloads `first.od.example` on demand without requesting a new certificate from the CA.
    storage.reset_loads();
    let reloaded_acceptor = TcpListener::new("127.0.0.1:0")
        .acme()
        .directory("local", "http://127.0.0.1:1/directory")
        .storage(storage.clone())
        .cache_capacity(2)
        .add_domain("bootstrap.example")
        .ocsp(OcspConfig {
            disable_stapling: true,
            ..Default::default()
        })
        .add_issuer(issuer.clone())
        .on_demand(Arc::new(OnDemandConfig {
            decision_func: Some(Arc::new(|name| name.ends_with(".od.example"))),
            host_allowlist: None,
            rate_limit: None,
            obtain_func: None,
        }))
        .try_bind()
        .await
        .unwrap();
    let reloaded_addr = reloaded_acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let reloaded_server =
        tokio::spawn(Server::new(reloaded_acceptor).serve(Router::new().goal(ok_handler)));

    handshake_until_ready(&client, reloaded_addr, "first.od.example").await;
    assert!(
        storage.cert_loads_for("first.od.example") >= 1,
        "evicted On-Demand certificate must reload from persistent Storage"
    );
    assert_eq!(
        issuer.calls.load(Ordering::SeqCst),
        3,
        "reloading an evicted certificate from Storage must not trigger a new CA issuance"
    );

    reloaded_server.abort();
}

#[tokio::test]
async fn listener_preserves_all_static_domains_on_first_handshake_when_capacity_is_smaller() {
    let _ = salvo_core::conn::rustls::default_crypto_provider()
        .as_ref()
        .clone()
        .install_default();

    let (issuer, client) = LocalIssuer::new();
    let dir = tempfile::tempdir().unwrap();
    let storage = TrackingStorage::new(dir.path());

    let acceptor = TcpListener::new("127.0.0.1:0")
        .acme()
        .directory("local", "http://127.0.0.1:1/directory")
        .storage(storage.clone())
        .cache_capacity(1)
        .domains(vec![
            "s1.example".to_owned(),
            "s2.example".to_owned(),
            "s3.example".to_owned(),
        ])
        .ocsp(OcspConfig {
            disable_stapling: true,
            ..Default::default()
        })
        .add_issuer(issuer.clone())
        .try_bind()
        .await
        .unwrap();

    assert_eq!(issuer.calls.load(Ordering::SeqCst), 3);

    let addr = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let server = tokio::spawn(Server::new(acceptor).serve(Router::new().goal(ok_handler)));

    storage.reset_loads();
    // Every pre-configured static domain remains protected and succeeds on the very first
    // synchronous TLS handshake even though `cache_capacity(1) < 3`.
    for host in ["s1.example", "s2.example", "s3.example"] {
        assert!(
            try_tls_handshake(&client, addr, host).await,
            "static domain {host} must succeed on the first TLS handshake"
        );
        assert_eq!(storage.cert_loads_for(host), 0);
    }
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 3);

    server.abort();
}

#[tokio::test]
async fn listener_preserves_multi_static_domains_on_first_handshake_under_low_capacity_on_demand() {
    let _ = salvo_core::conn::rustls::default_crypto_provider()
        .as_ref()
        .clone()
        .install_default();

    let (issuer, client) = LocalIssuer::new();
    let dir = tempfile::tempdir().unwrap();
    let storage = TrackingStorage::new(dir.path());

    let acceptor = TcpListener::new("127.0.0.1:0")
        .acme()
        .directory("local", "http://127.0.0.1:1/directory")
        .storage(storage.clone())
        .cache_capacity(1)
        .domains(vec![
            "bootstrap1.example".to_owned(),
            "bootstrap2.example".to_owned(),
        ])
        .ocsp(OcspConfig {
            disable_stapling: true,
            ..Default::default()
        })
        .add_issuer(issuer.clone())
        .on_demand(Arc::new(OnDemandConfig {
            decision_func: Some(Arc::new(|name| name.ends_with(".od.example"))),
            host_allowlist: None,
            rate_limit: None,
            obtain_func: None,
        }))
        .try_bind()
        .await
        .unwrap();

    let addr = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();
    let server = tokio::spawn(Server::new(acceptor).serve(Router::new().goal(ok_handler)));

    assert_eq!(issuer.calls.load(Ordering::SeqCst), 2);

    // Issue two On-Demand certificates under configured `cache_capacity(1)`.
    // Effective capacity is `2 static + 1 on-demand = 3`, so `od2` evicts `od1` while both
    // pre-configured static domains remain permanently resident.
    handshake_until_ready(&client, addr, "od1.od.example").await;
    handshake_until_ready(&client, addr, "od2.od.example").await;
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 4);

    storage.reset_loads();
    for host in ["bootstrap1.example", "bootstrap2.example", "od2.od.example"] {
        assert!(
            try_tls_handshake(&client, addr, host).await,
            "{host} must succeed on its very first synchronous TLS handshake"
        );
        assert_eq!(storage.cert_loads_for(host), 0);
    }
    assert!(
        !try_tls_handshake(&client, addr, "od1.od.example").await,
        "older On-Demand certificate must be evicted when the On-Demand slot rotates"
    );
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 4);

    server.abort();
}
