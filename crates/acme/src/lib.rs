#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(test, allow(clippy::unwrap_used))]
//! Automatic HTTPS/TLS certificate management for Salvo via the ACME protocol.
//!
//! This crate integrates [certon](https://crates.io/crates/certon), a
//! production-grade ACME client, with Salvo's listener/acceptor system.
//!
//! ## Features
//!
//! - **Multiple issuers**: Let's Encrypt, ZeroSSL, or any ACME-compatible CA.
//! - **Multiple challenge types**: HTTP-01, TLS-ALPN-01, DNS-01.
//! - **On-demand TLS**: obtain certificates at handshake time.
//! - **OCSP stapling**: automatic OCSP response fetching and stapling.
//! - **Multiple key types**: ECDSA P-256/P-384/P-521, RSA, Ed25519.
//! - **Persistent storage**: pluggable storage backend via [`Storage`].
//! - **Bounded in-memory cache**: configurable [`CertCache`] capacity via
//!   [`AcmeConfigBuilder::cache_capacity`] and [`AcmeListenerBuilder::cache_capacity`].
//! - **Background renewal**: automatic certificate renewal and OCSP refresh.
//!
//! Initial certificate management is synchronous. TLS-ALPN-01 validation is
//! served on the bound TLS listener while it obtains its first certificate.
//! For HTTP-01, start the challenge router on port 80 before awaiting TLS bind.
//! Initial management errors are logged while available certificates remain
//! usable. Background maintenance renews cached certificates; a domain that has
//! never obtained a certificate is not automatically retried by that maintenance.
//! Certificates and account keys are stored in memory unless a cache path or
//! custom storage is configured. Maintenance follows the lifetime of the shared
//! TLS configuration and stops when its last owner is dropped.
//! ACME connections use the same authenticated TLS metadata and ALPN enforcement
//! as the standard rustls listener; HTTP/2 over TLS does not require enabling h2c.
//!
//! ## Certificate key type
//!
//! Salvo ACME defaults to [`KeyType::EcdsaP256`] for newly generated
//! certificate private keys. RSA key types remain available for compatibility,
//! but they are explicit opt-in via [`AcmeConfigBuilder::key_type`] or
//! [`AcmeListenerBuilder::key_type`].
//!
//! ## In-Memory Certificate Cache Capacity
//!
//! [`AcmeConfigBuilder::cache_capacity`] and [`AcmeListenerBuilder::cache_capacity`] control the
//! maximum number of certificates retained in the in-memory [`CertCache`]:
//!
//! - **Default and `0` semantics**: Defaults to `0` (unlimited in-memory capacity); passing `0`
//!   explicitly also disables capacity-based eviction.
//! - **Evictable scope & protected static floor**: Capacity eviction applies only to the in-memory
//!   [`CertCache`] and never deletes persisted certificates or private keys in [`Storage`] /
//!   [`FileStorage`] (which remain available to reload on demand without CA re-issuance).
//!   Pre-configured static ACME domains (configured via [`AcmeConfigBuilder::domains`] /
//!   [`AcmeConfigBuilder::add_domain`]) are protected from capacity-induced TLS service loss: when
//!   `capacity > 0`, `salvo-acme` enforces an effective in-memory capacity floor of at least
//!   `unique_static_domains` (or `unique_static_domains + 1` when [`OnDemandConfig`] is enabled).
//!   Capacity eviction therefore evicts On-Demand TLS certificates via `certon`'s Clock
//!   (second-chance) policy while keeping every pre-configured static domain resident for immediate
//!   first-handshake TLS resolution and continuous background renewal.
//! - **When cached entries may exceed `capacity`**: Total cached certificates in memory can exceed
//!   a non-zero configured `capacity` when the pre-configured static domain set exceeds `capacity`
//!   (or equals `capacity` when [`OnDemandConfig`] is enabled, due to the `+ 1` On-Demand slot), or
//!   when protected unmanaged static certificates (`managed = false`, manually imported into
//!   [`CertCache`]) exceed the effective capacity (including admitting one evictable managed entry
//!   when all resident entries at or above capacity are unmanaged).
//!
//! ## Key Directory Access Boundaries & Deployment Verification
//!
//! Configuring [`AcmeConfigBuilder::cache_path`] or [`AcmeListenerBuilder::cache_path`] backs
//! persistent ACME storage with [`FileStorage`]. On Unix, `FileStorage` creates subdirectories
//! with mode `0700` and private keys (`.key`) / lock files with mode `0600`, while existing
//! ancestor directories keep their permissions; on Windows, ACLs must be configured by the
//! operator on the root directory before startup. Never point `cache_path` at `/tmp`, `%TEMP%`,
//! or any untrusted/world-writable directory tree.
//!
//! Operators should configure and verify four boundaries at deployment time:
//!
//! 1. **Service account ownership & restricted root permissions**:
//!    - Unix: create `cache_path` owned by the dedicated service account with mode `0700` beneath
//!      root- or service-owned non-world-writable ancestors.
//!    - Windows: atomically replace `<root>`'s DACL **first** — disabling inheritance and granting
//!      `(OI)(CI)` full control **only** to the dedicated service account, `NT AUTHORITY\SYSTEM`
//!      (`S-1-5-18`), and `BUILTIN\Administrators` (`S-1-5-32-544`), stripping all inherited and
//!      pre-existing explicit ACEs (`BUILTIN\Users`, `Authenticated Users`, `Everyone`, etc.) — and
//!      **then** reset any pre-existing descendants (`"$root\*"`) so they inherit from the
//!      already-hardened `<root>` (never run `icacls "$root" /reset /t` on `<root>` itself before
//!      locking `<root>`, because resetting `<root>` temporarily restores parent `BUILTIN\Users`
//!      inheritance, and prefer well-known SIDs so localized Windows installations do not fail
//!      account-name lookup):
//!
//!      ```powershell
//!      & {
//!          $ErrorActionPreference = 'Stop'
//!          $root = "C:\ProgramData\salvo-acme"
//!          New-Item -ItemType Directory -Force -Path $root | Out-Null
//!          $acl = New-Object System.Security.AccessControl.DirectorySecurity
//!          $acl.SetAccessRuleProtection($true, $false)
//!          foreach ($id in @(
//!              [System.Security.Principal.NTAccount]"<ServiceAccount>",
//!              [System.Security.Principal.SecurityIdentifier]"S-1-5-18",
//!              [System.Security.Principal.SecurityIdentifier]"S-1-5-32-544"
//!          )) {
//!              $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule(
//!                  $id, "FullControl", "ContainerInherit,ObjectInherit", "None", "Allow"
//!              )))
//!          }
//!          if ($PSVersionTable.PSEdition -eq "Core") {
//!              $dir = [System.IO.DirectoryInfo]$root
//!              [System.IO.FileSystemAclExtensions]::SetAccessControl($dir, $acl)
//!          } else {
//!              ([System.IO.DirectoryInfo]$root).SetAccessControl($acl)
//!          }
//!          icacls "$root\*" /reset /t
//!          if ($LASTEXITCODE -ne 0) { throw "icacls failed ($LASTEXITCODE)" }
//!      }
//!      ```
//!
//! 2. **Directory inheritance for `certificates/`, `acme/`, and `locks/`**: Verify newly created
//!    `certificates/`, `acme/`, and `locks/` subdirectories carry `0700` on Unix or inherited
//!    `(OI)(CI)` private ACEs on Windows with no `Users` / `Everyone` grants.
//! 3. **Temporary staging files (`.certon-write-*.tmp`)**: `FileStorage` stages atomic updates via
//!    sibling `.certon-write-<random>.tmp` files before renaming them over `.key`. Verify staging
//!    files are created with mode `0600` on Unix and inherit the restricted `(OI)(CI)` DACL on
//!    Windows before rename.
//! 4. **Post-renewal / post-rotation verification with two accounts**: Because renewal replaces
//!    `.key` with a new `.certon-write-*.tmp` inode via atomic rename, verify both initially and
//!    after a renewal/rotation that the **service account** can read, write, and rotate keys while
//!    an **unrelated ordinary account** cannot traverse `cache_path` or read any `.key` or
//!    `.certon-write-*.tmp` file.
//!
//! ## Quick Start - HTTP-01
//!
//! ```ignore
//! use salvo_acme::AcmeListener;
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn hello() -> &'static str {
//!     "Hello World"
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let router = Router::new().get(hello);
//!     let mut challenge_router = Router::new();
//!     let listener = TcpListener::new("0.0.0.0:443")
//!         .acme()
//!         .cache_path("acme/letsencrypt")
//!         .add_domain("example.com")
//!         .http01_challenge(&mut challenge_router);
//!     // The CA must reach port 80 while TLS binding obtains its first certificate.
//!     let http = TcpListener::new("0.0.0.0:80").bind().await;
//!     let http_task = tokio::spawn(Server::new(http).serve(challenge_router));
//!     let acceptor = listener.bind().await;
//!     Server::new(acceptor).serve(router).await;
//!     http_task.abort();
//! }
//! ```
//!
//! ## Quick Start - TLS-ALPN-01
//!
//! ```ignore
//! use salvo_acme::AcmeListener;
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn hello() -> &'static str {
//!     "Hello World"
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let router = Router::new().get(hello);
//!     let acceptor = TcpListener::new("0.0.0.0:443")
//!         .acme()
//!         .cache_path("acme/letsencrypt")
//!         .add_domain("example.com")
//!         .bind().await;
//!     Server::new(acceptor).serve(router).await;
//! }
//! ```

use salvo_core::cfg_feature;

mod config;
#[cfg(test)]
#[path = "tests.rs"]
mod integration_tests;
mod listener;
mod memory_storage;
mod solvers;

use std::collections::HashMap;
use std::sync::Arc;

pub use config::{AcmeConfig, AcmeConfigBuilder};
pub use listener::{AcmeAcceptor, AcmeListenerBuilder};
use salvo_core::conn::tcp::TcpListener;
use salvo_core::http::StatusError;
use salvo_core::{Depot, FlowCtrl, Handler, Request, Response, async_trait};
use tokio::net::ToSocketAddrs;
use tokio::sync::RwLock;

cfg_feature! {
    #![feature = "quinn"]
    pub use listener::AcmeQuinnListener;
}

// ---------------------------------------------------------------------------
// Re-exports from certon for advanced usage
// ---------------------------------------------------------------------------

/// Re-export the entire `certon` crate for advanced configuration.
pub use certon;
pub use certon::{
    AcmeIssuer, AcmeIssuerBuilder, CertCache, CertIssuer, CertManager as CertonConfig,
    CertManagerBuilder as CertonConfigBuilder, CertResolver, Certificate, DistributedSolver,
    Dns01Solver, DnsProvider, FileStorage, Http01Solver, IssuedCertificate, IssuerPolicy, KeyType,
    LETS_ENCRYPT_PRODUCTION, LETS_ENCRYPT_STAGING, MaintenanceConfig, Manager, OcspConfig,
    OnDemandConfig, PreChecker, Revoker, Solver, Storage, TlsAlpn01Solver, ZEROSSL_PRODUCTION,
    ZeroSslIssuer,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Well known ACME challenge path.
pub(crate) const WELL_KNOWN_PATH: &str = "/.well-known/acme-challenge";

/// Challenge type for ACME.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum ChallengeType {
    /// HTTP-01 challenge.
    ///
    /// Reference: <https://letsencrypt.org/docs/challenge-types/#http-01-challenge>
    Http01,
    /// TLS-ALPN-01 challenge.
    ///
    /// Reference: <https://letsencrypt.org/docs/challenge-types/#tls-alpn-01>
    TlsAlpn01,
    /// DNS-01 challenge.
    ///
    /// Reference: <https://letsencrypt.org/docs/challenge-types/#dns-01-challenge>
    Dns01,
}

// ---------------------------------------------------------------------------
// HTTP-01 challenge handler (Salvo Handler implementation)
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub(crate) struct DistributedHttp01 {
    pub(crate) storage: Option<Arc<dyn Storage>>,
    pub(crate) issuer_prefixes: Vec<String>,
}

/// Handler for HTTP-01 ACME challenges.
///
/// Reads challenge tokens from a shared map that is populated by the ACME
/// issuance flow, falling back to distributed [`Storage`] when configured.
/// This handler should be registered on the router at
/// `/.well-known/acme-challenge/{token}`.
pub struct Http01Handler {
    pub(crate) keys: Arc<RwLock<HashMap<String, String>>>,
    pub(crate) distributed: Arc<std::sync::RwLock<DistributedHttp01>>,
}
impl std::fmt::Debug for Http01Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http01Handler").finish()
    }
}

impl Http01Handler {
    fn request_host(req: &Request) -> Option<&str> {
        req.uri().authority().map(|a| a.as_str()).or_else(|| {
            req.headers()
                .get(salvo_core::http::header::HOST)
                .and_then(|h| h.to_str().ok())
        })
    }
}

#[async_trait]
impl Handler for Http01Handler {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        if !matches!(
            *req.method(),
            salvo_core::http::Method::GET | salvo_core::http::Method::HEAD
        ) {
            res.headers_mut().insert(
                salvo_core::http::header::ALLOW,
                salvo_core::http::HeaderValue::from_static("GET, HEAD"),
            );
            res.render(StatusError::method_not_allowed());
            return;
        }
        if let Some(token) = req.params().get("token") {
            if !certon::http_handler::is_valid_challenge_token(token) {
                res.render(StatusError::not_found().brief("invalid challenge token"));
                return;
            }
            // First check our local map.
            let keys = self.keys.read().await;
            if let Some(value) = keys.get(token) {
                res.render(value.as_bytes());
                return;
            }
            drop(keys);

            // Fall back to certon's global active challenge map.
            if let Some(value) = certon::solvers::get_active_challenge(token) {
                res.render(value.as_bytes());
                return;
            }

            // Fall back to shared certon storage for distributed HTTP-01 challenges.
            let distributed = self
                .distributed
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let (Some(storage), Some(host)) = (distributed.storage, Self::request_host(req)) {
                let challenge_path = format!("{WELL_KNOWN_PATH}/{token}");
                let prefixes = if distributed.issuer_prefixes.is_empty() {
                    vec![String::new()]
                } else {
                    distributed.issuer_prefixes
                };
                for prefix in prefixes {
                    let lookup = certon::http_handler::HttpChallengeHandler::with_prefix(
                        self.keys.clone(),
                        Some(storage.clone()),
                        prefix,
                    );
                    match lookup
                        .try_handle_http_request(req.method().as_str(), host, &challenge_path)
                        .await
                    {
                        Ok(Some((200, value))) => {
                            res.render(value.as_bytes());
                            return;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(
                                error = ?error,
                                "distributed ACME HTTP-01 challenge storage lookup failed"
                            );
                            res.render(StatusError::service_unavailable());
                            return;
                        }
                    }
                }
            }

            // Log only the length, not the token itself, so log/APM/SIEM
            // pipelines do not become a credential surface for the ACME
            // challenge flow.
            tracing::error!(
                token_len = token.len(),
                "key not found for ACME challenge token"
            );
            res.render(StatusError::not_found().brief("challenge token not found"));
        } else {
            res.render(StatusError::not_found().brief("missing token"));
        }
    }
}

/// Extension trait for Listener to support ACME.
pub trait AcmeListener {
    /// Enable ACME support for the listener.
    fn acme(self) -> AcmeListenerBuilder<Self>
    where
        Self: Sized;
}

impl<T> AcmeListener for TcpListener<T>
where
    T: ToSocketAddrs + Send + 'static,
{
    fn acme(self) -> AcmeListenerBuilder<Self> {
        AcmeListenerBuilder::new(self)
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::StatusCode;
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};

    use super::*;

    #[tokio::test]
    async fn http01_handler_serves_known_token() {
        let keys = Arc::new(RwLock::new(HashMap::from([(
            "known".to_owned(),
            "key-authorization".to_owned(),
        )])));
        let handler = Http01Handler {
            keys,
            distributed: Default::default(),
        };
        let router = Router::with_path(format!("{WELL_KNOWN_PATH}/{{token}}")).goal(handler);

        let mut response = TestClient::get("http://127.0.0.1/.well-known/acme-challenge/known")
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(
            response.headers()["content-type"],
            "application/octet-stream"
        );
        assert_eq!(response.take_string().await.unwrap(), "key-authorization");
    }

    #[tokio::test]
    async fn http01_handler_rejects_unknown_token() {
        let handler = Http01Handler {
            keys: Arc::new(RwLock::new(HashMap::new())),
            distributed: Default::default(),
        };
        let router = Router::with_path(format!("{WELL_KNOWN_PATH}/{{token}}")).goal(handler);

        let response = TestClient::get("http://127.0.0.1/.well-known/acme-challenge/unknown")
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND));
    }

    #[tokio::test]
    async fn http01_handler_enforces_method_and_token_syntax_before_lookup() {
        let keys = Arc::new(RwLock::new(HashMap::from([(
            "bad.token".to_owned(),
            "should-never-be-served".to_owned(),
        )])));
        let handler = Http01Handler {
            keys,
            distributed: Default::default(),
        };
        let router = Router::with_path(format!("{WELL_KNOWN_PATH}/{{token}}")).goal(handler);
        let service = Service::new(router);

        let post_res = TestClient::post("http://127.0.0.1/.well-known/acme-challenge/known")
            .send(&service)
            .await;
        assert_eq!(post_res.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));
        assert_eq!(post_res.headers()["allow"], "GET, HEAD");

        for invalid in ["bad.token", "bad:token", &"a".repeat(129)] {
            let res = TestClient::get(format!(
                "http://127.0.0.1/.well-known/acme-challenge/{invalid}"
            ))
            .send(&service)
            .await;
            assert_eq!(res.status_code, Some(StatusCode::NOT_FOUND));
        }
    }

    #[tokio::test]
    async fn http01_handler_loads_distributed_challenge_from_shared_storage() {
        struct NoopLocalSolver;
        #[async_trait]
        impl Solver for NoopLocalSolver {
            async fn present(&self, _: &str, _: &str, _: &str) -> certon::Result<()> {
                Ok(())
            }
            async fn cleanup(&self, _: &str, _: &str, _: &str) -> certon::Result<()> {
                Ok(())
            }
        }

        let shared_storage: Arc<dyn Storage> = Arc::new(memory_storage::MemoryStorage::default());
        let ca_url = "https://acme-cluster.example/directory";

        // Configure listener on node B: call `http01_challenge` BEFORE `.storage(...)` and
        // `.directory(...)` to ensure builder order does not prevent distributed lookups.
        let mut challenge_router = Router::new();
        let _listener_b = TcpListener::new("127.0.0.1:0")
            .acme()
            .http01_challenge(&mut challenge_router)
            .directory("cluster_ca", ca_url)
            .storage(shared_storage.clone())
            .add_domain("cluster.example.com");

        // Node A presents an HTTP-01 challenge into the shared storage via DistributedSolver.
        let prefix = certon::storage::issuer_key(ca_url);
        let distributed_solver = DistributedSolver::with_prefix(
            Box::new(NoopLocalSolver),
            shared_storage.clone(),
            prefix,
        );
        let token = "distToken_123";
        let key_auth = "distToken_123.accountThumbprint_456";
        distributed_solver
            .present("cluster.example.com", token, key_auth)
            .await
            .unwrap();

        let service = Service::new(challenge_router);

        // Matching domain serves the key authorization from shared storage.
        let mut ok_res = TestClient::get(format!(
            "http://cluster.example.com/.well-known/acme-challenge/{token}"
        ))
        .send(&service)
        .await;
        assert_eq!(ok_res.status_code, Some(StatusCode::OK));
        assert_eq!(ok_res.take_string().await.unwrap(), key_auth);

        // Mismatched Host header must not leak another domain's distributed challenge token.
        let wrong_host = TestClient::get(format!(
            "http://other.example.com/.well-known/acme-challenge/{token}"
        ))
        .send(&service)
        .await;
        assert_eq!(wrong_host.status_code, Some(StatusCode::NOT_FOUND));

        // After cleanup on node A, node B returns 404.
        distributed_solver
            .cleanup("cluster.example.com", token, key_auth)
            .await
            .unwrap();
        let cleaned_res = TestClient::get(format!(
            "http://cluster.example.com/.well-known/acme-challenge/{token}"
        ))
        .send(&service)
        .await;
        assert_eq!(cleaned_res.status_code, Some(StatusCode::NOT_FOUND));
    }
}
