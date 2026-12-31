//! Local CA integration: no production ACME endpoints or privileged ports.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rcgen::{CertificateParams, CertificateSigningRequestParams, CertifiedIssuer, IsCa, KeyPair};
use salvo_core::conn::tcp::{TcpAcceptor, TcpListener};
use salvo_core::conn::{Accepted, Acceptor, Holding, Listener};
use salvo_core::fuse::ArcFusePolicy;
use salvo_core::http::StatusCode;
use salvo_core::writing::Text;
use salvo_core::{Depot, FlowCtrl, Handler, Request, Response, Router, Server, async_trait};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
};
use x509_parser::prelude::FromDer;

use crate::listener::default_crypto_provider;
use crate::{AcmeListenerBuilder, ChallengeType};

#[derive(Debug)]
struct BoundListener(TcpAcceptor, usize, Arc<AtomicUsize>);

#[derive(Debug)]
struct FaultyAcceptor {
    inner: TcpAcceptor,
    errors_left: usize,
    observed: Arc<AtomicUsize>,
}

impl Acceptor for FaultyAcceptor {
    type Coupler = <TcpAcceptor as Acceptor>::Coupler;
    type Stream = <TcpAcceptor as Acceptor>::Stream;

    fn holdings(&self) -> &[Holding] {
        self.inner.holdings()
    }

    async fn accept(
        &mut self,
        policy: Option<ArcFusePolicy>,
    ) -> std::io::Result<Accepted<Self::Coupler, Self::Stream>> {
        if self.errors_left > 0 {
            self.errors_left -= 1;
            self.observed.fetch_add(1, Ordering::SeqCst);
            return Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted));
        }
        self.inner.accept(policy).await
    }
}

impl Listener for BoundListener {
    type Acceptor = FaultyAcceptor;

    async fn try_bind(self) -> salvo_core::Result<Self::Acceptor> {
        Ok(FaultyAcceptor {
            inner: self.0,
            errors_left: self.1,
            observed: self.2,
        })
    }
}

struct ServerTask(tokio::task::JoinHandle<()>);

impl Drop for ServerTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct MockCa {
    base: String,
    tls_addr: SocketAddr,
    http_base: Option<String>,
    key_auth: Mutex<String>,
    certificate: Mutex<String>,
    issuer: CertifiedIssuer<'static, KeyPair>,
    validated: AtomicBool,
    selected: Mutex<Vec<String>>,
}

struct MockCaHandler(Arc<MockCa>);

impl std::ops::Deref for MockCaHandler {
    type Target = MockCa;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl Handler for MockCaHandler {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        res.headers_mut()
            .insert("replay-nonce", "local-test-nonce".parse().unwrap());
        let value = match req.uri().path() {
            "/directory" => {
                json!({"newNonce":format!("{}/nonce", self.base), "newAccount":format!("{}/account", self.base), "newOrder":format!("{}/order", self.base), "revokeCert":format!("{}/revoke", self.base), "keyChange":format!("{}/key", self.base)})
            }
            "/nonce" => json!({}),
            "/account" => {
                let envelope: Value = serde_json::from_slice(req.payload().await.unwrap()).unwrap();
                let protected: Value = serde_json::from_slice(
                    &URL_SAFE_NO_PAD
                        .decode(envelope["protected"].as_str().unwrap())
                        .unwrap(),
                )
                .unwrap();
                let jwk = &protected["jwk"];
                // RFC 7638 canonical EC members, independent of serde map features.
                let canonical = format!(
                    r#"{{"crv":"{}","kty":"{}","x":"{}","y":"{}"}}"#,
                    jwk["crv"].as_str().unwrap(),
                    jwk["kty"].as_str().unwrap(),
                    jwk["x"].as_str().unwrap(),
                    jwk["y"].as_str().unwrap()
                );
                *self.key_auth.lock().await = format!(
                    "local-token.{}",
                    URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()))
                );
                res.headers_mut().insert(
                    "location",
                    format!("{}/account/1", self.base).parse().unwrap(),
                );
                json!({"status":"valid"})
            }
            "/order" => {
                res.headers_mut().insert(
                    "location",
                    format!("{}/order/1", self.base).parse().unwrap(),
                );
                json!({"status":"pending", "authorizations":[format!("{}/authorization", self.base)], "finalize":format!("{}/finalize", self.base)})
            }
            "/authorization" => {
                json!({"status":if self.validated.load(Ordering::SeqCst) { "valid" } else { "pending" }, "identifier":{"type":"dns","value":"example.com"}, "challenges":[{"type":"http-01","token":"local-token","url":format!("{}/challenge/http", self.base)}, {"type":"tls-alpn-01","token":"local-token","url":format!("{}/challenge/tls", self.base)}]})
            }
            path @ ("/challenge/http" | "/challenge/tls") => {
                self.selected.lock().await.push(path.into());
                let key_auth = self.key_auth.lock().await.clone();
                if path.ends_with("http") {
                    let response = reqwest::get(format!(
                        "{}/.well-known/acme-challenge/local-token",
                        self.http_base
                            .as_ref()
                            .expect("HTTP mode starts challenge router")
                    ))
                    .await
                    .unwrap();
                    assert_eq!(response.status().as_u16(), 200);
                    assert_eq!(response.text().await.unwrap(), key_auth);
                } else {
                    challenge_handshake(self.tls_addr, &key_auth).await.unwrap();
                }
                self.validated.store(true, Ordering::SeqCst);
                json!({"type":if path.ends_with("http") { "http-01" } else { "tls-alpn-01" }, "url":format!("{}{}", self.base, path), "token":"local-token", "status":"valid"})
            }
            "/finalize" => {
                let envelope: Value = serde_json::from_slice(req.payload().await.unwrap()).unwrap();
                let payload: Value = serde_json::from_slice(
                    &URL_SAFE_NO_PAD
                        .decode(envelope["payload"].as_str().unwrap())
                        .unwrap(),
                )
                .unwrap();
                let csr = URL_SAFE_NO_PAD
                    .decode(payload["csr"].as_str().unwrap())
                    .unwrap();
                let csr = CertificateSigningRequestParams::from_der(&csr.into()).unwrap();
                *self.certificate.lock().await = csr.signed_by(&self.issuer).unwrap().pem();
                json!({"status":"valid","certificate":format!("{}/certificate", self.base)})
            }
            "/certificate" => {
                res.render(Text::Plain(self.certificate.lock().await.clone()));
                return;
            }
            path => panic!("unexpected local CA request: {path}"),
        };
        res.render(Text::Json(value.to_string()));
    }
}

#[derive(Debug)]
struct ChallengeVerifier([u8; 32]);

impl ServerCertVerifier for ChallengeVerifier {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let invalid = || Error::General("invalid ACME challenge certificate".into());
        if name.to_str() != "example.com" {
            return Err(invalid());
        }
        let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert.as_ref())
            .map_err(|_| invalid())?;
        let extension = cert
            .extensions()
            .iter()
            .find(|extension| extension.oid.to_id_string() == "1.3.6.1.5.5.7.1.31")
            .ok_or_else(invalid)?;
        let mut expected = vec![0x04, 0x20];
        expected.extend_from_slice(&self.0);
        let names = cert
            .subject_alternative_name()
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        if !extension.critical
            || extension.value != expected
            || names.value.general_names
                != [x509_parser::extensions::GeneralName::DNSName("example.com")]
        {
            return Err(invalid());
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_challenge_signature(message, cert, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_challenge_signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        default_crypto_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn verify_challenge_signature(
    message: &[u8],
    cert: &CertificateDer<'_>,
    signature: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, Error> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert.as_ref())
        .map_err(|_| Error::General("invalid challenge certificate".into()))?;
    for (scheme, algorithms) in default_crypto_provider()
        .signature_verification_algorithms
        .mapping
    {
        if *scheme == signature.scheme
            && algorithms.iter().any(|algorithm| {
                algorithm
                    .verify_signature(
                        cert.public_key().subject_public_key.data.as_ref(),
                        message,
                        signature.signature(),
                    )
                    .is_ok()
            })
        {
            return Ok(HandshakeSignatureValid::assertion());
        }
    }
    Err(Error::General(
        "invalid challenge handshake signature".into(),
    ))
}

async fn challenge_handshake(addr: SocketAddr, key_auth: &str) -> std::io::Result<()> {
    let mut config = ClientConfig::builder_with_provider(default_crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ChallengeVerifier(
            Sha256::digest(key_auth.as_bytes()).into(),
        )))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"acme-tls/1".to_vec()];
    let stream = tokio::net::TcpStream::connect(addr).await?;
    let stream = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("example.com").unwrap(), stream)
        .await?;
    assert_eq!(
        stream.get_ref().1.alpn_protocol(),
        Some(b"acme-tls/1".as_slice())
    );
    Ok(())
}

async fn initial_issuance(
    challenge_type: ChallengeType,
    accept_errors: usize,
    check_cached_restart: bool,
) {
    let tls = TcpListener::new("127.0.0.1:0").try_bind().await.unwrap();
    let tls_addr = tls.local_addr().unwrap();
    let ca = TcpListener::new("127.0.0.1:0").try_bind().await.unwrap();
    let base = format!("http://{}", ca.local_addr().unwrap());
    let directory = tempfile::tempdir().unwrap();
    let observed = Arc::new(AtomicUsize::new(0));
    let mut listener =
        AcmeListenerBuilder::new(BoundListener(tls, accept_errors, observed.clone()))
            .add_domain("example.com")
            .directory("local", format!("{base}/directory"))
            .cache_path(directory.path());
    let mut http_task = None;
    let mut http_base = None;
    if challenge_type == ChallengeType::Http01 {
        let mut router = Router::new();
        listener = listener.http01_challenge(&mut router);
        let http = TcpListener::new("127.0.0.1:0").try_bind().await.unwrap();
        http_base = Some(format!("http://{}", http.local_addr().unwrap()));
        http_task = Some(ServerTask(tokio::spawn(Server::new(http).serve(router))));
    }
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let state = Arc::new(MockCa {
        base,
        tls_addr,
        http_base,
        key_auth: Mutex::new(String::new()),
        certificate: Mutex::new(String::new()),
        issuer: CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap(),
        validated: AtomicBool::new(false),
        selected: Mutex::new(Vec::new()),
    });
    let _ca_task = ServerTask(tokio::spawn(
        Server::new(ca).serve(Router::with_path("{**}").goal(MockCaHandler(state.clone()))),
    ));
    let acceptor = tokio::time::timeout(std::time::Duration::from_secs(15), listener.try_bind())
        .await
        .unwrap()
        .unwrap();
    assert!(state.validated.load(Ordering::SeqCst));
    assert_eq!(observed.load(Ordering::SeqCst), accept_errors);
    assert_eq!(
        *state.selected.lock().await,
        [if challenge_type == ChallengeType::Http01 {
            "/challenge/http"
        } else {
            "/challenge/tls"
        }]
    );
    if let Some(base) = &state.http_base {
        let response = reqwest::get(format!("{base}/.well-known/acme-challenge/local-token"))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), StatusCode::NOT_FOUND.as_u16());
    }
    let mut server = ServerTask(tokio::spawn(Server::new(acceptor).serve(Router::new())));
    let mut roots = RootCertStore::empty();
    roots.add(state.issuer.der().clone()).unwrap();
    let config = Arc::new(
        ClientConfig::builder_with_provider(default_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let stream = tokio::net::TcpStream::connect(tls_addr).await.unwrap();
    TlsConnector::from(config.clone())
        .connect(ServerName::try_from("example.com").unwrap(), stream)
        .await
        .unwrap();
    // The temporary certificate must be removed after CA validation.
    let error = challenge_handshake(tls_addr, &state.key_auth.lock().await)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error
                .get_ref()
                .and_then(|error| error.downcast_ref::<Error>()),
            Some(Error::AlertReceived(
                tokio_rustls::rustls::AlertDescription::AccessDenied
            ))
        ),
        "{error:?}"
    );
    if check_cached_restart {
        server.0.abort();
        assert!((&mut server.0).await.unwrap_err().is_cancelled());
        let tcp = TcpListener::new("127.0.0.1:0").try_bind().await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let observed = Arc::new(AtomicUsize::new(0));
        let listener = AcmeListenerBuilder::new(BoundListener(tcp, 1, observed.clone()))
            .add_domain("example.com")
            .directory("local", format!("{}/directory", state.base))
            .cache_path(directory.path());
        let acceptor = tokio::time::timeout(std::time::Duration::from_secs(2), listener.try_bind())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.load(Ordering::SeqCst), 1);
        let _cached_server = ServerTask(tokio::spawn(Server::new(acceptor).serve(Router::new())));
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        TlsConnector::from(config)
            .connect(ServerName::try_from("example.com").unwrap(), stream)
            .await
            .unwrap();
        // Cached startup does not need another CA order or challenge.
        assert_eq!(state.selected.lock().await.len(), 1);
    }
    drop(http_task);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_tls_alpn_initial_issuance_and_cleanup() {
    initial_issuance(ChallengeType::TlsAlpn01, 0, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn built_in_http01_initial_issuance_and_cleanup() {
    initial_issuance(ChallengeType::Http01, 0, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_accept_errors_preserve_initial_issuance_and_cached_certificates() {
    initial_issuance(ChallengeType::TlsAlpn01, 1, true).await;
}

mod key_directory_boundary_tests {
    use std::io::Write;
    use std::path::Path;

    use certon::storage::Storage;

    use crate::AcmeConfig;

    const ACCOUNT_KEY_STORAGE_PATH: &str =
        "acme/acme-v02.api.letsencrypt.org/users/service@example.com/account.key";
    const CERT_KEY_STORAGE_PATH: &str =
        "certificates/acme-v02.api.letsencrypt.org/example.com/example.com.key";
    const CERT_PEM_STORAGE_PATH: &str =
        "certificates/acme-v02.api.letsencrypt.org/example.com/example.com.crt";

    const ACCOUNT_KEY_PEM: &[u8] =
        b"-----BEGIN PRIVATE KEY-----\nacme-account-private-key-v1\n-----END PRIVATE KEY-----\n";
    const INITIAL_CERT_KEY_PEM: &[u8] =
        b"-----BEGIN PRIVATE KEY-----\ncert-private-key-initial-v1\n-----END PRIVATE KEY-----\n";
    const ROTATED_CERT_KEY_PEM: &[u8] =
        b"-----BEGIN PRIVATE KEY-----\ncert-private-key-rotated-v2\n-----END PRIVATE KEY-----\n";
    const SAMPLE_CERT_PEM: &[u8] =
        b"-----BEGIN CERTIFICATE-----\nsample-public-cert\n-----END CERTIFICATE-----\n";

    fn assert_no_staging_temp_files(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !(name.starts_with(".certon-write-") && name.ends_with(".tmp")),
                "unexpected leftover staging temp file {name:?} in {dir:?}"
            );
        }
    }

    #[cfg(unix)]
    const UNPRIV_KEY_PROBE_DIR_ENV: &str = "SALVO_ACME_KEY_PROBE_DIR";
    #[cfg(unix)]
    const UNPRIV_KEY_PROBE_FILE_ENV: &str = "SALVO_ACME_KEY_PROBE_FILE";

    #[cfg(unix)]
    #[test]
    fn acme_key_dir_unprivileged_read_probe() {
        use std::io::ErrorKind;
        use std::os::unix::fs::MetadataExt;

        let dir_target = std::env::var_os(UNPRIV_KEY_PROBE_DIR_ENV);
        let file_target = std::env::var_os(UNPRIV_KEY_PROBE_FILE_ENV);
        if dir_target.is_none() && file_target.is_none() {
            return;
        }

        // Use `/tmp` explicitly rather than `$TMPDIR`, which is often a mode-`0700` directory
        // owned by the invoking user (e.g. macOS `/var/folders/.../T/` under `sudo` or
        // `pam_tmpdir` / Nix builds) and inaccessible after dropping to UID 65534 (`nobody`).
        let probe_tmp = tempfile::Builder::new()
            .prefix("salvo-acme-probe-")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let euid = std::fs::symlink_metadata(probe_tmp.path()).unwrap().uid();
        assert_ne!(euid, 0, "unprivileged probe must not run as root");

        if let Some(dir_path) = dir_target {
            let err = std::fs::read_dir(&dir_path)
                .expect_err("unrelated account must not list restricted ACME cache directory");
            assert_eq!(
                err.kind(),
                ErrorKind::PermissionDenied,
                "expected PermissionDenied listing {dir_path:?}, got {err:?}"
            );
        }
        if let Some(file_path) = file_target {
            let err = std::fs::read(&file_path)
                .expect_err("unrelated account must not read ACME private key or staging file");
            assert_eq!(
                err.kind(),
                ErrorKind::PermissionDenied,
                "expected PermissionDenied reading {file_path:?}, got {err:?}"
            );
        }
        println!("SALVO_ACME_KEY_PROBE_DENIED");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acme_cache_path_enforces_unix_key_directory_staging_and_rotation_boundaries() {
        use std::fs::{DirBuilder, OpenOptions, Permissions, set_permissions};
        use std::io::ErrorKind;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
        use std::os::unix::process::CommandExt;
        use std::path::PathBuf;
        use std::process::Command;

        struct RestoreMode {
            path: PathBuf,
            mode: u32,
        }

        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = set_permissions(&self.path, Permissions::from_mode(self.mode));
            }
        }

        #[derive(Clone, Copy)]
        struct UnprivilegedTarget {
            uid: u32,
            gid: u32,
            explicit: bool,
        }

        fn effective_uid(reference_dir: &Path) -> u32 {
            std::fs::symlink_metadata(reference_dir).unwrap().uid()
        }

        fn unprivileged_ids(euid: u32) -> Option<UnprivilegedTarget> {
            let raw_uid_env = std::env::var("SALVO_TEST_UNPRIVILEGED_UID").ok();
            let env_uid = raw_uid_env
                .as_deref()
                .and_then(|val| val.parse::<u32>().ok())
                .filter(|&uid| uid != 0 && uid != euid);
            let env_gid = std::env::var("SALVO_TEST_UNPRIVILEGED_GID")
                .ok()
                .and_then(|val| val.parse::<u32>().ok());
            if let Some(uid) = env_uid {
                Some(UnprivilegedTarget {
                    uid,
                    gid: env_gid.unwrap_or(uid),
                    explicit: true,
                })
            } else if raw_uid_env.is_none() && euid == 0 {
                Some(UnprivilegedTarget {
                    uid: 65534,
                    gid: env_gid.unwrap_or(65534),
                    explicit: false,
                })
            } else {
                None
            }
        }

        fn assert_unrelated_account_denied(
            outer_dir: &Path,
            cache_dir: &Path,
            secret_file: &Path,
            target: UnprivilegedTarget,
        ) {
            let exe = std::env::current_exe().unwrap();
            let run_probe = |bin: &Path| {
                Command::new(bin)
                    .args([
                        "--exact",
                        "integration_tests::key_directory_boundary_tests::acme_key_dir_unprivileged_read_probe",
                        "--nocapture",
                    ])
                    .env(UNPRIV_KEY_PROBE_DIR_ENV, cache_dir)
                    .env(UNPRIV_KEY_PROBE_FILE_ENV, secret_file)
                    .uid(target.uid)
                    .gid(target.gid)
                    .output()
            };

            let output = match run_probe(&exe) {
                Ok(out) => out,
                // Single-UID rootless user namespaces (`unshare -Ur`, rootless containers without
                // subuid mappings) report `euid == 0` while leaving UID/GID 65534 unmapped.
                Err(err) if err.kind() == ErrorKind::InvalidInput && !target.explicit => return,
                Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                    let copied = outer_dir.join("acme-unpriv-probe-bin");
                    if !copied.exists() {
                        std::fs::copy(&exe, &copied).unwrap();
                        set_permissions(&copied, Permissions::from_mode(0o755)).unwrap();
                    }
                    match run_probe(&copied) {
                        Ok(out) => out,
                        Err(err) if err.kind() == ErrorKind::InvalidInput && !target.explicit => {
                            return;
                        }
                        Err(err) => {
                            panic!("failed to spawn copied unprivileged ACME key probe: {err:?}")
                        }
                    }
                }
                Err(err) => panic!("failed to spawn unprivileged ACME key probe: {err:?}"),
            };

            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("SALVO_ACME_KEY_PROBE_DENIED"),
                "unprivileged ACME key probe failed (status={:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
        }

        let outer_dir = tempfile::Builder::new()
            .prefix("salvo-acme-boundary-")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        set_permissions(outer_dir.path(), Permissions::from_mode(0o755)).unwrap();
        let euid = effective_uid(outer_dir.path());

        let cache_dir = outer_dir.path().join("acme-cache");
        let mut dir_builder = DirBuilder::new();
        dir_builder.mode(0o700);
        dir_builder.create(&cache_dir).unwrap();
        set_permissions(&cache_dir, Permissions::from_mode(0o700)).unwrap();

        let acme_config = AcmeConfig::builder()
            .cache_path(&cache_dir)
            .add_domain("example.com")
            .build()
            .unwrap();
        let storage = certon::FileStorage::new(acme_config.cache_path.as_deref().unwrap());

        // 1) Acquire lock and write initial account key, certificate, and private key.
        let lock_token = storage.lock("issue_cert_example.com").await.unwrap();
        storage
            .store(ACCOUNT_KEY_STORAGE_PATH, ACCOUNT_KEY_PEM)
            .await
            .unwrap();
        storage
            .store(CERT_PEM_STORAGE_PATH, SAMPLE_CERT_PEM)
            .await
            .unwrap();
        storage
            .store(CERT_KEY_STORAGE_PATH, INITIAL_CERT_KEY_PEM)
            .await
            .unwrap();

        let account_key_path = cache_dir.join(ACCOUNT_KEY_STORAGE_PATH);
        let cert_key_path = cache_dir.join(CERT_KEY_STORAGE_PATH);
        let cert_pem_path = cache_dir.join(CERT_PEM_STORAGE_PATH);
        let cert_leaf_dir = cert_key_path.parent().unwrap();
        let account_leaf_dir = account_key_path.parent().unwrap();
        let locks_dir = cache_dir.join("locks");

        // 2) Verify 0700 modes across root and newly created subdirectories.
        for dir in [
            cache_dir.as_path(),
            &cache_dir.join("certificates"),
            cert_leaf_dir,
            &cache_dir.join("acme"),
            account_leaf_dir,
            locks_dir.as_path(),
        ] {
            let meta = std::fs::symlink_metadata(dir).unwrap();
            assert!(meta.is_dir(), "{dir:?} should be a directory");
            assert_eq!(
                meta.mode() & 0o777,
                0o700,
                "directory {dir:?} must restrict group/other access (0o700)"
            );
        }

        // Verify initial key and lock files carry 0600 while public cert carries 0644.
        assert_eq!(
            std::fs::symlink_metadata(&account_key_path).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::symlink_metadata(&cert_key_path).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::symlink_metadata(&cert_pem_path).unwrap().mode() & 0o777,
            0o644
        );
        let mut lock_count = 0usize;
        for lock_entry in std::fs::read_dir(&locks_dir).unwrap() {
            let lock_path = lock_entry.unwrap().path();
            if lock_path.is_file() {
                lock_count += 1;
                assert_eq!(
                    std::fs::symlink_metadata(&lock_path).unwrap().mode() & 0o777,
                    0o600
                );
            }
        }
        assert!(lock_count >= 1, "expected advisory lock file under locks/");

        // 3) Verify `.certon-write-*.tmp` staging file carries 0600 and blocks unrelated accounts
        //    before atomic rename into `.key`.
        let staged_tmp = cert_leaf_dir.join(".certon-write-0123456789abcdef0123456789abcdef.tmp");
        {
            let mut tmp_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staged_tmp)
                .unwrap();
            tmp_file.write_all(ROTATED_CERT_KEY_PEM).unwrap();
            tmp_file.sync_all().unwrap();
        }
        assert_eq!(
            std::fs::symlink_metadata(&staged_tmp).unwrap().mode() & 0o777,
            0o600
        );
        if let Some(target) = unprivileged_ids(euid) {
            assert_unrelated_account_denied(outer_dir.path(), &cache_dir, &staged_tmp, target);
        }
        std::fs::remove_file(&staged_tmp).unwrap();

        // 4) Rotate/overwrite the private key via FileStorage atomic `.certon-write-*.tmp` ->
        //    `.key` replacement and verify both service-account read/write and unrelated-account
        //    denial.
        storage
            .store(CERT_KEY_STORAGE_PATH, ROTATED_CERT_KEY_PEM)
            .await
            .unwrap();
        storage
            .unlock("issue_cert_example.com", &lock_token)
            .await
            .unwrap();

        assert_no_staging_temp_files(cert_leaf_dir);
        assert_no_staging_temp_files(account_leaf_dir);

        // Service account can read rotated `.key` and `account.key`.
        assert_eq!(
            storage.load(CERT_KEY_STORAGE_PATH).await.unwrap(),
            ROTATED_CERT_KEY_PEM
        );
        assert_eq!(
            storage.load(ACCOUNT_KEY_STORAGE_PATH).await.unwrap(),
            ACCOUNT_KEY_PEM
        );
        assert_eq!(
            std::fs::symlink_metadata(&cert_key_path).unwrap().mode() & 0o777,
            0o600
        );

        // Unrelated ordinary account cannot list `cache_dir` or read rotated `.key` /
        // `account.key`.
        if let Some(target) = unprivileged_ids(euid) {
            assert_unrelated_account_denied(outer_dir.path(), &cache_dir, &cert_key_path, target);
            assert_unrelated_account_denied(
                outer_dir.path(),
                &cache_dir,
                &account_key_path,
                target,
            );
        } else {
            // Unprivileged runner: verify kernel POSIX DAC enforcement denies reading a `.key`
            // path when directory search / file read bits are absent.
            let denied_dir = outer_dir.path().join("dac-denied-cache");
            let mut denied_builder = DirBuilder::new();
            denied_builder.mode(0o700);
            denied_builder.create(&denied_dir).unwrap();
            let _restore_dir = RestoreMode {
                path: denied_dir.clone(),
                mode: 0o700,
            };
            let denied_key = denied_dir.join("rotated.key");
            std::fs::write(&denied_key, ROTATED_CERT_KEY_PEM).unwrap();
            set_permissions(&denied_key, Permissions::from_mode(0o600)).unwrap();
            set_permissions(&denied_dir, Permissions::from_mode(0o000)).unwrap();

            let err = std::fs::read(&denied_key)
                .expect_err("directory without traversal permission must block reading .key");
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn acme_cache_path_enforces_windows_icacls_inheritance_staging_and_rotation_boundaries() {
        use std::ffi::OsStr;
        use std::process::Command;

        const SDDL_LOCAL_SYSTEM: &str = concat!("S", "Y");
        const SDDL_LOCAL_SERVICE: &str = concat!("L", "S");
        const SDDL_NETWORK_SERVICE: &str = concat!("N", "S");
        const SDDL_BUILTIN_ADMINS: &str = concat!("B", "A");
        const SDDL_LOCAL_ADMIN: &str = concat!("L", "A");

        fn current_user_sid() -> String {
            let output = Command::new("whoami").args(["/user"]).output().unwrap();
            assert!(
                output.status.success(),
                "whoami /user failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            stdout
                .split_whitespace()
                .rfind(|token| {
                    token.starts_with("S-1-")
                        && token.len() > 4
                        && token[4..]
                            .chars()
                            .all(|ch| ch.is_ascii_digit() || ch == '-')
                })
                .unwrap_or_else(|| {
                    panic!("expected valid SID from whoami /user, got raw output:\n{stdout}")
                })
                .to_owned()
        }

        fn has_service_ace(sddl: &str, ace_prefix: &str, service_sid: &str) -> bool {
            let mut trustees = vec![service_sid];
            // Windows SDDL abbreviates built-in Administrator RID -500 (`LA`) and well-known
            // service SIDs (`SY`, `LS`, `NS`) to two-letter trustee aliases instead of raw SIDs.
            if service_sid.ends_with("-500") {
                trustees.push(SDDL_LOCAL_ADMIN);
            } else if service_sid == "S-1-5-18" {
                trustees.push(SDDL_LOCAL_SYSTEM);
            } else if service_sid == "S-1-5-19" {
                trustees.push(SDDL_LOCAL_SERVICE);
            } else if service_sid == "S-1-5-20" {
                trustees.push(SDDL_NETWORK_SERVICE);
            }
            trustees
                .into_iter()
                .any(|trustee| sddl.contains(&format!("{ace_prefix}{trustee})")))
        }

        fn run_icacls(args: &[&OsStr]) {
            let output = Command::new("icacls").args(args).output().unwrap();
            assert!(
                output.status.success(),
                "icacls {args:?} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        fn save_sddl(target: &Path, scratch_dir: &Path, tag: &str) -> String {
            let acl_file = scratch_dir.join(format!("{tag}.sddl"));
            run_icacls(&[
                target.as_os_str(),
                OsStr::new("/save"),
                acl_file.as_os_str(),
            ]);
            let bytes = std::fs::read(&acl_file).unwrap();
            assert!(
                bytes.len() >= 2 && bytes.len().is_multiple_of(2),
                "expected UTF-16LE SDDL output from icacls /save for {target:?}"
            );
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            let decoded = String::from_utf16_lossy(&units);
            decoded
                .trim_start_matches('\u{feff}')
                .lines()
                .find(|line| line.trim_start().starts_with("D:"))
                .unwrap_or_else(|| panic!("missing DACL SDDL line for {target:?} in:\n{decoded}"))
                .trim()
                .to_owned()
        }

        fn has_broad_principal_ace(sddl: &str) -> bool {
            // Check well-known SDDL trustees and raw SIDs for:
            // - BUILTIN\Users (S-1-5-32-545)
            // - Authenticated Users (S-1-5-11)
            // - Everyone / World (S-1-1-0)
            // - BUILTIN\Guests (S-1-5-32-546)
            // - Anonymous (S-1-5-7)
            [
                concat!(";", "B", "U)"),
                ";S-1-5-32-545)",
                concat!(";", "A", "U)"),
                ";S-1-5-11)",
                concat!(";", "W", "D)"),
                ";S-1-1-0)",
                concat!(";", "B", "G)"),
                ";S-1-5-32-546)",
                concat!(";", "A", "N)"),
                ";S-1-5-7)",
            ]
            .iter()
            .any(|needle| sddl.contains(needle))
        }

        // Unit checks on SDDL trustee matching for ordinary SIDs, RID -500 (`LA`), and service
        // accounts (`LS` / `NS`).
        assert!(has_service_ace(
            &format!("D:PAI(A;OICI;FA;;;{SDDL_LOCAL_ADMIN})"),
            "(A;OICI;FA;;;",
            "S-1-5-21-111-222-333-500",
        ));
        assert!(has_service_ace(
            &format!("D:PAI(A;OICI;FA;;;{SDDL_LOCAL_SERVICE})"),
            "(A;OICI;FA;;;",
            "S-1-5-19",
        ));
        assert!(has_service_ace(
            &format!("D:PAI(A;OICI;FA;;;{SDDL_NETWORK_SERVICE})"),
            "(A;OICI;FA;;;",
            "S-1-5-20",
        ));
        assert!(!has_service_ace(
            &format!("D:PAI(A;OICI;FA;;;{SDDL_LOCAL_ADMIN})"),
            "(A;OICI;FA;;;",
            "S-1-5-21-111-222-333-1001",
        ));

        let outer_dir = tempfile::tempdir().unwrap();
        let sddl_scratch = tempfile::tempdir().unwrap();
        let service_sid = current_user_sid();

        // Control check: confirm `has_broad_principal_ace` detects `BUILTIN\Users` when granted.
        let control_dir = outer_dir.path().join("unrestricted-control");
        std::fs::create_dir_all(&control_dir).unwrap();
        run_icacls(&[
            control_dir.as_os_str(),
            OsStr::new("/grant"),
            OsStr::new("*S-1-5-32-545:(OI)(CI)R"),
        ]);
        let control_key = control_dir.join("control.key");
        std::fs::write(&control_key, b"control").unwrap();
        let control_sddl = save_sddl(&control_key, sddl_scratch.path(), "control");
        assert!(
            has_broad_principal_ace(&control_sddl),
            "control file with BUILTIN\\Users grant must be flagged: {control_sddl}"
        );

        // 1) Configure restricted root ACL on `cache_dir` before startup: strip inheritance and
        //    broad principals, granting `(OI)(CI)F` to the service account, SYSTEM (`*S-1-5-18`),
        //    and Administrators (`*S-1-5-32-544`).
        let cache_dir = outer_dir.path().join("acme-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let service_grant = format!("*{service_sid}:(OI)(CI)F");
        run_icacls(&[
            cache_dir.as_os_str(),
            OsStr::new("/inheritance:r"),
            OsStr::new("/grant:r"),
            OsStr::new(&service_grant),
            OsStr::new("*S-1-5-18:(OI)(CI)F"),
            OsStr::new("*S-1-5-32-544:(OI)(CI)F"),
            OsStr::new("/remove"),
            OsStr::new("*S-1-5-32-545"),
            OsStr::new("*S-1-5-11"),
            OsStr::new("*S-1-1-0"),
            OsStr::new("*S-1-5-32-546"),
            OsStr::new("*S-1-5-7"),
        ]);

        let root_sddl = save_sddl(&cache_dir, sddl_scratch.path(), "root");
        assert!(
            root_sddl.starts_with("D:P"),
            "cache_dir must have a protected DACL (/inheritance:r): {root_sddl}"
        );
        assert!(
            !has_broad_principal_ace(&root_sddl),
            "cache_dir must strip Users/Authenticated Users/Everyone: {root_sddl}"
        );
        assert!(
            has_service_ace(&root_sddl, "(A;OICI;FA;;;", &service_sid),
            "cache_dir must grant OICI FA to service account ({service_sid}): {root_sddl}"
        );
        assert!(root_sddl.contains(&format!("(A;OICI;FA;;;{SDDL_LOCAL_SYSTEM})")));
        assert!(root_sddl.contains(&format!("(A;OICI;FA;;;{SDDL_BUILTIN_ADMINS})")));

        let acme_config = AcmeConfig::builder()
            .cache_path(&cache_dir)
            .add_domain("example.com")
            .build()
            .unwrap();
        let storage = certon::FileStorage::new(acme_config.cache_path.as_deref().unwrap());

        // 2) Exercise lock acquisition and initial key/certificate creation through `FileStorage`.
        let lock_token = storage.lock("issue_cert_example.com").await.unwrap();
        storage
            .store(ACCOUNT_KEY_STORAGE_PATH, ACCOUNT_KEY_PEM)
            .await
            .unwrap();
        storage
            .store(CERT_PEM_STORAGE_PATH, SAMPLE_CERT_PEM)
            .await
            .unwrap();
        storage
            .store(CERT_KEY_STORAGE_PATH, INITIAL_CERT_KEY_PEM)
            .await
            .unwrap();

        let account_key_path = cache_dir.join(ACCOUNT_KEY_STORAGE_PATH);
        let cert_key_path = cache_dir.join(CERT_KEY_STORAGE_PATH);
        let cert_leaf_dir = cert_key_path.parent().unwrap();
        let account_leaf_dir = account_key_path.parent().unwrap();
        let locks_dir = cache_dir.join("locks");

        for (idx, subdir) in [
            cache_dir.join("certificates"),
            cert_leaf_dir.to_path_buf(),
            cache_dir.join("acme"),
            account_leaf_dir.to_path_buf(),
            locks_dir.clone(),
        ]
        .iter()
        .enumerate()
        {
            let dir_sddl = save_sddl(subdir, sddl_scratch.path(), &format!("subdir-{idx}"));
            assert!(
                !has_broad_principal_ace(&dir_sddl),
                "subdirectory {subdir:?} leaked broad principal ACE: {dir_sddl}"
            );
            assert!(
                has_service_ace(&dir_sddl, ";FA;;;", &service_sid) && dir_sddl.contains("OICIID"),
                "subdirectory {subdir:?} must inherit (OI)(CI)(I)(F): {dir_sddl}"
            );
            assert!(dir_sddl.contains(&format!(";FA;;;{SDDL_LOCAL_SYSTEM})")));
            assert!(dir_sddl.contains(&format!(";FA;;;{SDDL_BUILTIN_ADMINS})")));
        }

        // 3) Verify `.certon-write-*.tmp` staging file inherits the private DACL before rename.
        let staged_tmp = cert_leaf_dir.join(".certon-write-0123456789abcdef0123456789abcdef.tmp");
        {
            let mut tmp_file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged_tmp)
                .unwrap();
            tmp_file.write_all(ROTATED_CERT_KEY_PEM).unwrap();
            tmp_file.sync_all().unwrap();
        }
        let tmp_sddl = save_sddl(&staged_tmp, sddl_scratch.path(), "staged-tmp");
        assert!(
            !has_broad_principal_ace(&tmp_sddl),
            "staging file {staged_tmp:?} must not grant Users/Authenticated Users/Everyone: {tmp_sddl}"
        );
        assert!(
            has_service_ace(&tmp_sddl, "(A;ID;FA;;;", &service_sid),
            "staging file {staged_tmp:?} must inherit service-account FA ACE: {tmp_sddl}"
        );
        assert!(tmp_sddl.contains(&format!("(A;ID;FA;;;{SDDL_LOCAL_SYSTEM})")));
        assert!(tmp_sddl.contains(&format!("(A;ID;FA;;;{SDDL_BUILTIN_ADMINS})")));
        std::fs::remove_file(&staged_tmp).unwrap();

        // 4) Perform key rotation/overwrite via `FileStorage::store` (which writes a new
        //    `.certon-write-*.tmp` inode and atomically renames it over `example.com.key`), then
        //    verify service-account readability and post-rotation inherited private DACL.
        storage
            .store(CERT_KEY_STORAGE_PATH, ROTATED_CERT_KEY_PEM)
            .await
            .unwrap();
        storage
            .unlock("issue_cert_example.com", &lock_token)
            .await
            .unwrap();

        assert_no_staging_temp_files(cert_leaf_dir);
        assert_no_staging_temp_files(account_leaf_dir);

        assert_eq!(
            storage.load(CERT_KEY_STORAGE_PATH).await.unwrap(),
            ROTATED_CERT_KEY_PEM
        );
        assert_eq!(
            storage.load(ACCOUNT_KEY_STORAGE_PATH).await.unwrap(),
            ACCOUNT_KEY_PEM
        );

        for (tag, file_path) in [
            ("rotated-cert-key", cert_key_path.as_path()),
            ("account-key", account_key_path.as_path()),
        ] {
            let file_sddl = save_sddl(file_path, sddl_scratch.path(), tag);
            assert!(
                !has_broad_principal_ace(&file_sddl),
                "private key {file_path:?} leaked broad principal ACE after write/rotation: {file_sddl}"
            );
            assert!(
                has_service_ace(&file_sddl, "(A;ID;FA;;;", &service_sid),
                "private key {file_path:?} must carry inherited service-account FA ACE: {file_sddl}"
            );
            assert!(file_sddl.contains(&format!("(A;ID;FA;;;{SDDL_LOCAL_SYSTEM})")));
            assert!(file_sddl.contains(&format!("(A;ID;FA;;;{SDDL_BUILTIN_ADMINS})")));
        }
    }
}
