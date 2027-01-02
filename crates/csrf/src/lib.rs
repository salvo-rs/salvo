#![cfg_attr(test, allow(clippy::unwrap_used))]
//! CSRF middleware for Salvo web framework.
//!
//! CSRF middleware for Salvo that provides CSRF (Cross-Site Request Forgery) protection.
//!
//! CSRF token systems commonly use one of two rotation strategies:
//!
//! - [`CsrfRotationPolicy::PerSession`]: reuse the same token until it expires or disappears from
//!   the configured store. This is the default because it works well with page refreshes, browser
//!   back or forward navigation, and multiple tabs.
//! - [`CsrfRotationPolicy::PerRequest`]: rotate the token after every accepted request. This
//!   shortens the lifetime of each token, but clients must always submit the latest token from the
//!   most recent response.
//!
//! Rotation policy is independent from storage. Tokens can be saved in cookies via
//! [`CookieStore`](struct.CookieStore.html) or in session via
//! [`SessionStore`](struct.SessionStore.html). [`SessionStore`](struct.SessionStore.html) need to
//! work with `salvo-session` crate.
//!
//! Use [`Csrf::rotation_policy`] to opt into request-level rotation when needed.
//! If saving a newly issued or rotated token fails, the middleware responds with
//! HTTP 500 and does not execute downstream handlers or expose the unsaved token.
//!
//! Read more: <https://salvo.rs>
#![doc(html_favicon_url = "https://salvo.rs/favicon-32x32.png")]
#![doc(html_logo_url = "https://salvo.rs/images/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};

mod finder;

pub use finder::{CsrfTokenFinder, FormFinder, HeaderFinder, JsonFinder};
use rand::RngExt;
use rand::distr::StandardUniform;
use salvo_core::handler::Skipper;
use salvo_core::http::StatusCode;
use salvo_core::{Depot, FlowCtrl, Handler, Request, Response, async_trait, cfg_feature};
use subtle::ConstantTimeEq;

cfg_feature! {
    #![feature = "cookie-store"]

    mod cookie_store;
    pub use cookie_store::CookieStore;

    /// Helper function to create a `CookieStore`.
    #[must_use]
    pub fn cookie_store() -> CookieStore {
        CookieStore::new()
    }
}
cfg_feature! {
    #![feature = "session-store"]

    mod session_store;
    pub use session_store::SessionStore;

    /// Helper function to create a `SessionStore`.
    #[must_use]
    pub fn session_store() -> SessionStore {
        SessionStore::new()
    }
}
cfg_feature! {
    #![feature = "bcrypt-cipher"]

    mod bcrypt_cipher;
    pub use bcrypt_cipher::BcryptCipher;

    /// Helper function to create a `Csrf` using a keyed `BcryptCipher`.
    pub fn bcrypt_csrf<S>(secret: [u8; 32], store: S, finder: impl CsrfTokenFinder) -> Csrf<BcryptCipher, S> where S: CsrfStore {
        Csrf::new(BcryptCipher::new(secret), store, finder)
    }
}
cfg_feature! {
    #![all(feature = "bcrypt-cipher", feature = "cookie-store")]
    /// Helper function to create a `Csrf` using a keyed `BcryptCipher` and `CookieStore`.
    pub fn bcrypt_cookie_csrf(secret: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<BcryptCipher, CookieStore> {
        Csrf::new(BcryptCipher::new(secret), CookieStore::new(), finder)
    }
}
cfg_feature! {
    #![all(feature = "bcrypt-cipher", feature = "session-store")]
    /// Helper function to create a `Csrf` using a keyed `BcryptCipher` and `SessionStore`.
    pub fn bcrypt_session_csrf(secret: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<BcryptCipher, SessionStore> {
        Csrf::new(BcryptCipher::new(secret), SessionStore::new(), finder)
    }
}

cfg_feature! {
    #![feature = "hmac-cipher"]

    mod hmac_cipher;
    pub use hmac_cipher::HmacCipher;

    /// Helper function to create a `Csrf` use `HmacCipher`.
    pub fn hmac_csrf<S>(hmac_key: [u8; 32], store: S, finder: impl CsrfTokenFinder) -> Csrf<HmacCipher, S> where S: CsrfStore {
        Csrf::new(HmacCipher::new(hmac_key), store, finder)
    }
}
cfg_feature! {
    #![all(feature = "hmac-cipher", feature = "cookie-store")]
    /// Helper function to create a `Csrf` use `HmacCipher` and `CookieStore`.
    pub fn hmac_cookie_csrf(hmac_key: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<HmacCipher, CookieStore> {
        Csrf::new(HmacCipher::new(hmac_key), CookieStore::new(), finder)
    }
}
cfg_feature! {
    #![all(feature = "hmac-cipher", feature = "session-store")]
    /// Helper function to create a `Csrf` use `HmacCipher` and `SessionStore`.
    pub fn hmac_session_csrf(hmac_key: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<HmacCipher, SessionStore> {
        Csrf::new(HmacCipher::new(hmac_key), SessionStore::new(), finder)
    }
}

cfg_feature! {
    #![feature = "aes-gcm-cipher"]

    mod aes_gcm_cipher;
    pub use aes_gcm_cipher::AesGcmCipher;

    /// Helper function to create a `Csrf` use `AesGcmCipher`.
    pub fn aes_gcm_csrf<S>(aead_key: [u8; 32], store: S, finder: impl CsrfTokenFinder) -> Csrf<AesGcmCipher, S> where S: CsrfStore {
        Csrf::new(AesGcmCipher::new(aead_key), store, finder)
    }
}
cfg_feature! {
    #![all(feature = "aes-gcm-cipher", feature = "cookie-store")]
    /// Helper function to create a `Csrf` use `AesGcmCipher` and `CookieStore`.
    pub fn aes_gcm_cookie_csrf(aead_key: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<AesGcmCipher, CookieStore> {
        Csrf::new(AesGcmCipher::new(aead_key), CookieStore::new(), finder)
    }
}
cfg_feature! {
    #![all(feature = "aes-gcm-cipher", feature = "session-store")]
    /// Helper function to create a `Csrf` use `AesGcmCipher` and `SessionStore`.
    pub fn aes_gcm_session_csrf(aead_key: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<AesGcmCipher, SessionStore> {
        Csrf::new(AesGcmCipher::new(aead_key), SessionStore::new(), finder)
    }
}

cfg_feature! {
    #![feature = "ccp-cipher"]

    mod ccp_cipher;
    mod xccp_cipher;
    pub use ccp_cipher::CcpCipher;
    pub use xccp_cipher::XCcpCipher;

    /// Helper function to create a `Csrf` use `CcpCipher`.
    pub fn ccp_csrf<S>(aead_key: [u8; 32], store: S, finder: impl CsrfTokenFinder) -> Csrf<CcpCipher, S> where S: CsrfStore {
        Csrf::new(CcpCipher::new(aead_key), store, finder)
    }

    /// Helper function to create a `Csrf` using 192-bit extended-nonce [`XCcpCipher`] (`XChaCha20Poly1305`).
    pub fn xccp_csrf<S>(aead_key: [u8; 32], store: S, finder: impl CsrfTokenFinder) -> Csrf<XCcpCipher, S> where S: CsrfStore {
        Csrf::new(XCcpCipher::new(aead_key), store, finder)
    }
}
cfg_feature! {
    #![all(feature = "ccp-cipher", feature = "cookie-store")]
    /// Helper function to create a `Csrf` use `CcpCipher` and `CookieStore`.
    pub fn ccp_cookie_csrf(aead_key: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<CcpCipher, CookieStore> {
        Csrf::new(CcpCipher::new(aead_key), CookieStore::new(), finder)
    }

    /// Helper function to create a `Csrf` using 192-bit extended-nonce [`XCcpCipher`] and [`CookieStore`].
    pub fn xccp_cookie_csrf(aead_key: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<XCcpCipher, CookieStore> {
        Csrf::new(XCcpCipher::new(aead_key), CookieStore::new(), finder)
    }
}
cfg_feature! {
    #![all(feature = "ccp-cipher", feature = "session-store")]
    /// Helper function to create a `Csrf` use `CcpCipher` and `SessionStore`.
    pub fn ccp_session_csrf(aead_key: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<CcpCipher, SessionStore> {
        Csrf::new(CcpCipher::new(aead_key), SessionStore::new(), finder)
    }

    /// Helper function to create a `Csrf` using 192-bit extended-nonce [`XCcpCipher`] and [`SessionStore`].
    pub fn xccp_session_csrf(aead_key: [u8; 32], finder: impl CsrfTokenFinder) -> Csrf<XCcpCipher, SessionStore> {
        Csrf::new(XCcpCipher::new(aead_key), SessionStore::new(), finder)
    }
}

/// Key used to store the CSRF token in [`Depot`].
pub const CSRF_TOKEN_KEY: &str = "salvo.csrf.token";

/// Controls when a CSRF token is rotated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum CsrfRotationPolicy {
    /// Reuse the same token until it expires or disappears from the configured store.
    #[default]
    PerSession,
    /// Generate a new token for every accepted request.
    PerRequest,
}

fn default_skipper(req: &mut Request, _depot: &Depot) -> bool {
    req.method().is_safe()
}

fn bodyless_safe_skipper(req: &mut Request, _depot: &Depot) -> bool {
    use salvo_core::http::Method;
    matches!(
        *req.method(),
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    )
}

/// Storage backend for CSRF `(token, proof)` pairs.
pub trait CsrfStore: Send + Sync + 'static {
    /// Error type produced by store operations.
    type Error: StdError + Send + Sync + 'static;
    /// Load the previously saved `(token, proof)` pair from the store, if any.
    fn load<C: CsrfCipher>(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        cipher: &C,
    ) -> impl Future<Output = Option<(String, String)>> + Send;

    /// Load a `(token, proof)` pair verified against `cipher`.
    ///
    /// The default implementation calls [`Self::load`] and checks any returned pair with
    /// [`CsrfCipher::verify_async`], treating invalid or obsolete proofs as missing. Stores whose
    /// [`Self::load`] implementation already verifies candidates against `cipher` (such as
    /// `CookieStore` and `SessionStore`) can override this method to avoid redundant cipher
    /// verification.
    fn load_verified<C: CsrfCipher>(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        cipher: &C,
    ) -> impl Future<Output = Option<(String, String)>> + Send {
        async move {
            let (token, proof) = self.load(req, depot, cipher).await?;
            cipher
                .verify_async(&token, &proof)
                .await
                .then_some((token, proof))
        }
    }

    /// Save the `(token, proof)` pair to the store.
    fn save(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        token: &str,
        proof: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Generates and verifies CSRF token / proof pairs.
pub trait CsrfCipher: Send + Sync + 'static {
    /// Verify whether the given token matches the proof.
    fn verify(&self, token: &str, proof: &str) -> bool;
    /// Generate a new `(token, proof)` pair.
    fn generate(&self) -> (String, String);

    /// Verify a pair during asynchronous request processing.
    ///
    /// Expensive implementations should override this method to use bounded blocking work.
    fn verify_async(&self, token: &str, proof: &str) -> impl Future<Output = bool> + Send {
        async move { self.verify(token, proof) }
    }

    /// Generate a pair during asynchronous request processing.
    ///
    /// The default calls [`Self::generate`]. Expensive implementations should override it.
    fn generate_async(
        &self,
    ) -> impl Future<Output = Result<(String, String), salvo_core::Error>> + Send {
        async move { Ok(self.generate()) }
    }

    /// Generate `len` random bytes.
    fn random_bytes(&self, len: usize) -> Vec<u8> {
        rand::rng().sample_iter(StandardUniform).take(len).collect()
    }
}

/// Extension for Depot.
pub trait CsrfDepotExt {
    /// Get csrf token reference from depot.
    fn csrf_token(&self) -> Option<&str>;
}

impl CsrfDepotExt for Depot {
    #[inline]
    fn csrf_token(&self) -> Option<&str> {
        self.get::<String>(CSRF_TOKEN_KEY).map(|v| &**v).ok()
    }
}

/// Cross-Site Request Forgery (CSRF) protection middleware.
pub struct Csrf<C, S> {
    cipher: C,
    store: S,
    skipper: Box<dyn Skipper>,
    finders: Vec<Box<dyn CsrfTokenFinder>>,
    rotation_policy: CsrfRotationPolicy,
    token_masking: bool,
}

impl<C, S> Debug for Csrf<C, S>
where
    C: Debug,
    S: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Csrf")
            .field("cipher", &self.cipher)
            .field("store", &self.store)
            .field("rotation_policy", &self.rotation_policy)
            .field("token_masking", &self.token_masking)
            .finish()
    }
}

impl<C: CsrfCipher, S: CsrfStore> Csrf<C, S> {
    /// Create a new instance with [`CsrfRotationPolicy::PerSession`] and per-response BREACH
    /// one-time-pad token masking enabled by default.
    #[inline]
    #[must_use]
    pub fn new(cipher: C, store: S, finder: impl CsrfTokenFinder) -> Self {
        Self {
            cipher,
            store,
            skipper: Box::new(default_skipper),
            finders: vec![Box::new(finder)],
            rotation_policy: CsrfRotationPolicy::PerSession,
            token_masking: true,
        }
    }

    /// Add finder to find csrf token.
    #[inline]
    #[must_use]
    pub fn add_finder(mut self, finder: impl CsrfTokenFinder) -> Self {
        self.finders.push(Box::new(finder));
        self
    }

    /// Sets the [`Skipper`] used to bypass CSRF validation for matching requests.
    ///
    /// This replaces the default skipper, which skips safe request methods.
    #[inline]
    #[must_use]
    pub fn skipper(mut self, skipper: impl Skipper) -> Self {
        self.skipper = Box::new(skipper);
        self
    }

    /// Require CSRF token verification on `QUERY` requests as well, restricting
    /// automatic CSRF exemption strictly to bodyless `GET`, `HEAD`, `OPTIONS`, and
    /// `TRACE` requests.
    ///
    /// Recommended whenever endpoints are registered via `Router::goal` (which
    /// matches every HTTP method including `QUERY`) and perform state mutations.
    #[inline]
    #[must_use]
    pub fn protect_query(mut self) -> Self {
        self.skipper = Box::new(bodyless_safe_skipper);
        self
    }

    /// Sets the token rotation policy. Defaults to [`CsrfRotationPolicy::PerSession`].
    #[inline]
    #[must_use]
    pub fn rotation_policy(mut self, policy: CsrfRotationPolicy) -> Self {
        self.rotation_policy = policy;
        self
    }

    /// Enables or disables per-response one-time-pad masking on [`CsrfDepotExt::csrf_token`].
    ///
    /// When enabled (the default), the stored session/cookie secret stays stable across browser
    /// tabs while [`CsrfDepotExt::csrf_token`] exposes a freshly masked token (`m.<base64url>`)
    /// on every response to mitigate BREACH compression side-channel attacks, and incoming unsafe
    /// requests must submit a masked token matching the stored secret.
    #[inline]
    #[must_use]
    pub fn token_masking(mut self, enabled: bool) -> Self {
        self.token_masking = enabled;
        self
    }

    // /// Clear all finders.
    // #[inline]
    // pub fn clear_finders(mut self) -> Self {
    //     self.finders = vec![];
    //     self
    // }

    // /// Sets all finders.
    // #[inline]
    // pub fn with_finders(mut self, finders: Vec<Box<dyn CsrfTokenFinder>>) -> Self {
    //     self.finders = finders;
    //     self
    // }

    async fn find_token(&self, req: &mut Request) -> Option<String> {
        for finder in self.finders.iter() {
            if let Some(token) = finder.find_token(req).await {
                return Some(token);
            }
        }
        None
    }

    async fn issue_token(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
    ) -> Result<String, ()> {
        let (token, proof) = self.cipher.generate_async().await.map_err(|error| {
            tracing::error!(error = ?error, "csrf token generation failed");
        })?;
        if let Err(e) = self.store.save(req, depot, res, &token, &proof).await {
            tracing::error!(error = ?e, "csrf token save failed");
            return Err(());
        }
        tracing::debug!("new csrf token generated");
        Ok(token)
    }

    fn expose_token(&self, raw_token: String) -> String {
        if self.token_masking {
            mask_csrf_token(&self.cipher, &raw_token)
        } else {
            raw_token
        }
    }

    fn verify_submitted_token(&self, submitted: &str, current_token: &str) -> bool {
        if !self.token_masking {
            return constant_time_eq(submitted.as_bytes(), current_token.as_bytes());
        }
        verify_masked_csrf_token(submitted, current_token)
    }
}

const MASKED_TOKEN_PREFIX: &str = "m.";

fn mask_csrf_token(cipher: &impl CsrfCipher, raw_token: &str) -> String {
    use base64::Engine;

    let raw = raw_token.as_bytes();
    let pad = cipher.random_bytes(raw.len());
    let mut combined = Vec::with_capacity(raw.len() * 2);
    combined.extend_from_slice(&pad);
    for (&r, &p) in raw.iter().zip(pad.iter()) {
        combined.push(r ^ p);
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(combined);
    format!("{MASKED_TOKEN_PREFIX}{encoded}")
}

fn verify_masked_csrf_token(submitted: &str, current_token: &str) -> bool {
    use base64::Engine;

    let Some(encoded) = submitted.strip_prefix(MASKED_TOKEN_PREFIX) else {
        return false;
    };
    let raw = current_token.as_bytes();
    let Some(combined_len) = raw.len().checked_mul(2) else {
        return false;
    };
    let Some(expected_b64_len) = base64::encoded_len(combined_len, false) else {
        return false;
    };
    if encoded.len() != expected_b64_len {
        return false;
    }
    let Ok(mut decoded) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded) else {
        return false;
    };
    if decoded.len() != combined_len {
        return false;
    }
    let (pad, masked) = decoded.split_at_mut(raw.len());
    for (p, &m) in pad.iter_mut().zip(masked.iter()) {
        *p ^= m;
    }
    bool::from(pad.ct_eq(raw))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    bool::from(a.ct_eq(b))
}

#[async_trait]
impl<C: CsrfCipher, S: CsrfStore> Handler for Csrf<C, S> {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        let skipped = self.skipper.skipped(req, depot);
        match self.store.load_verified(req, depot, &self.cipher).await {
            Some((current_token, _proof)) => {
                if !skipped {
                    if let Some(token) = self.find_token(req).await {
                        tracing::debug!("csrf token found in request");
                        // `store.load_verified` already verified `(current_token, proof)` against
                        // the cipher; comparing tokens in constant time avoids running an
                        // expensive second cipher verification (such as bcrypt) on unsafe requests.
                        if !self.verify_submitted_token(&token, &current_token) {
                            tracing::debug!(
                                "rejecting request due to invalid or expired csrf token"
                            );
                            res.status_code(StatusCode::FORBIDDEN);
                            ctrl.skip_rest();
                            return;
                        } else {
                            tracing::debug!("csrf token verification success");
                        }
                    } else {
                        tracing::debug!("rejecting request due to missing csrf token");
                        res.status_code(StatusCode::FORBIDDEN);
                        ctrl.skip_rest();
                        return;
                    }
                }

                let token = if matches!(self.rotation_policy, CsrfRotationPolicy::PerRequest) {
                    let Ok(token) = self.issue_token(req, depot, res).await else {
                        res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
                        ctrl.skip_rest();
                        return;
                    };
                    token
                } else {
                    current_token
                };
                depot.insert(CSRF_TOKEN_KEY, self.expose_token(token));
                ctrl.call_next(req, depot, res).await;
            }
            None => {
                if !skipped {
                    tracing::debug!("rejecting request due to missing csrf token",);
                    res.status_code(StatusCode::FORBIDDEN);
                    ctrl.skip_rest();
                } else {
                    let Ok(token) = self.issue_token(req, depot, res).await else {
                        res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
                        ctrl.skip_rest();
                        return;
                    };
                    depot.insert(CSRF_TOKEN_KEY, self.expose_token(token));
                    ctrl.call_next(req, depot, res).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::Method;
    use salvo_core::prelude::*;
    use salvo_core::test::{RequestBuilder, ResponseExt, TestClient};

    use super::*;

    #[tokio::test]
    async fn middleware_and_cookie_store_use_async_cipher_operations() {
        struct AsyncCipher;
        impl CsrfCipher for AsyncCipher {
            fn verify(&self, _token: &str, _proof: &str) -> bool {
                panic!("middleware must use async verification")
            }
            fn generate(&self) -> (String, String) {
                panic!("middleware must use async generation")
            }
            async fn verify_async(&self, token: &str, proof: &str) -> bool {
                token == "token" && proof == "proof"
            }
            async fn generate_async(&self) -> Result<(String, String), salvo_core::Error> {
                Ok(("token".into(), "proof".into()))
            }
        }
        let service = Service::new(
            Router::new()
                .hoop(
                    Csrf::new(
                        AsyncCipher,
                        CookieStore::new(),
                        HeaderFinder::new("x-csrf-token"),
                    )
                    .token_masking(false),
                )
                .get(get_index)
                .post(post_token),
        );
        let mut issued = TestClient::get("http://localhost/").send(&service).await;
        let cookie = issued.cookie("__Host-salvo.csrf").unwrap().to_string();
        assert_eq!(issued.take_string().await.unwrap(), "token");
        let accepted = TestClient::post("http://localhost/")
            .add_header("cookie", cookie, true)
            .add_header("x-csrf-token", "token", true)
            .send(&service)
            .await;
        assert_eq!(accepted.status_code, Some(StatusCode::OK));
    }

    #[tokio::test]
    async fn unsafe_request_verifies_stored_proof_once_and_ignores_shadowing_invalid_cookie() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingCipher(Arc<AtomicUsize>);
        impl CsrfCipher for CountingCipher {
            fn verify(&self, token: &str, proof: &str) -> bool {
                self.0.fetch_add(1, Ordering::SeqCst);
                token == "valid-token" && proof == "valid-proof"
            }
            fn generate(&self) -> (String, String) {
                ("valid-token".into(), "valid-proof".into())
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let service = Service::new(
            Router::new()
                .hoop(
                    Csrf::new(
                        CountingCipher(calls.clone()),
                        CookieStore::unprefixed(),
                        HeaderFinder::new("x-csrf-token"),
                    )
                    .token_masking(false),
                )
                .post(post_index),
        );

        // A valid request verifies the stored proof once during `store.load`
        // rather than invoking cipher verification twice.
        let ok = TestClient::post("http://localhost/")
            .add_header("cookie", "salvo.csrf=valid-token.valid-proof", true)
            .add_header("x-csrf-token", "valid-token", true)
            .send(&service)
            .await;
        assert_eq!(ok.status_code, Some(StatusCode::OK));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A trailing invalid sibling-domain cookie does not shadow an earlier valid cookie.
        calls.store(0, Ordering::SeqCst);
        let unshadowed = TestClient::post("http://localhost/")
            .add_header(
                "cookie",
                "salvo.csrf=valid-token.valid-proof; salvo.csrf=bogus.bogus",
                true,
            )
            .add_header("x-csrf-token", "valid-token", true)
            .send(&service)
            .await;
        assert_eq!(unshadowed.status_code, Some(StatusCode::OK));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[handler]
    async fn get_index(depot: &mut Depot) -> String {
        depot.csrf_token().unwrap().to_owned()
    }
    #[handler]
    async fn post_index() -> &'static str {
        "POST"
    }
    #[handler]
    async fn post_token(depot: &mut Depot) -> String {
        depot.csrf_token().unwrap().to_owned()
    }

    #[test]
    fn test_default_skipper_only_skips_safe_methods() {
        let depot = Depot::new();
        for method in [
            Method::GET,
            Method::HEAD,
            Method::OPTIONS,
            Method::TRACE,
            Method::QUERY,
        ] {
            let mut req = Request::new();
            *req.method_mut() = method.clone();
            assert!(default_skipper(&mut req, &depot), "{method}");
        }
        for method in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::CONNECT,
            Method::from_bytes(b"PROPFIND").unwrap(),
            Method::from_bytes(b"CUSTOM-WRITE").unwrap(),
        ] {
            let mut req = Request::new();
            *req.method_mut() = method.clone();
            assert!(!default_skipper(&mut req, &depot), "{method}");
        }
    }

    #[derive(Default)]
    struct TestCipher(std::sync::atomic::AtomicUsize);

    impl CsrfCipher for TestCipher {
        fn verify(&self, token: &str, proof: &str) -> bool {
            proof == format!("proof-{token}")
        }
        fn generate(&self) -> (String, String) {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let token = format!("secret-token-{n}");
            let proof = format!("proof-{token}");
            (token, proof)
        }
    }

    #[tokio::test]
    async fn test_extension_methods_require_valid_csrf_tokens() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        );
        let service = Service::new(Router::new().hoop(csrf).goal(get_index));
        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let token = res.take_string().await.unwrap();
        assert!(token.starts_with("m."));
        let cookie = res.cookie("__Host-salvo.csrf").unwrap().to_string();

        for method in ["PROPFIND", "CUSTOM-WRITE"] {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            let res = RequestBuilder::new("http://127.0.0.1:5801", method.clone())
                .send(&service)
                .await;
            assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN, "{method}");

            let res = RequestBuilder::new("http://127.0.0.1:5801", method.clone())
                .add_header("cookie", cookie.clone(), true)
                .send(&service)
                .await;
            assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN, "{method}");

            let res = RequestBuilder::new("http://127.0.0.1:5801", method.clone())
                .add_header("cookie", cookie.clone(), true)
                .add_header("x-csrf-token", "invalid-token", true)
                .send(&service)
                .await;
            assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN, "{method}");

            let mut res = RequestBuilder::new("http://127.0.0.1:5801", method.clone())
                .add_header("cookie", cookie.clone(), true)
                .add_header("x-csrf-token", token.clone(), true)
                .send(&service)
                .await;
            assert_eq!(res.status_code.unwrap(), StatusCode::OK, "{method}");
            let next_masked = res.take_string().await.unwrap();
            assert!(next_masked.starts_with("m."));
        }
    }

    #[tokio::test]
    async fn test_custom_skipper_replaces_safe_method_default() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        )
        .skipper(|req: &mut Request, _depot: &Depot| req.method().as_str() == "PROPFIND");
        let service = Service::new(Router::new().hoop(csrf).goal(get_index));

        let res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let mut res = RequestBuilder::new(
            "http://127.0.0.1:5801",
            Method::from_bytes(b"PROPFIND").unwrap(),
        )
        .send(&service)
        .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert!(!res.take_string().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_exposes_csrf_request_extensions() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index);
        let res = TestClient::get("http://127.0.0.1:5801").send(router).await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_adds_csrf_cookie_sets_request_token() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index);

        let mut res = TestClient::get("http://127.0.0.1:5801").send(router).await;

        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert!(res.take_string().await.unwrap().starts_with("m."));
        assert_ne!(res.cookie("__Host-salvo.csrf"), None);
    }

    #[cfg(feature = "session-store")]
    #[tokio::test]
    async fn test_session_store_without_session_middleware_returns_server_error() {
        let csrf = Csrf::new(
            TestCipher::default(),
            SessionStore::new(),
            HeaderFinder::new("x-csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index);

        let mut res = TestClient::get("http://127.0.0.1:5801").send(router).await;

        assert_eq!(res.status_code.unwrap(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_ne!(res.take_string().await.unwrap(), "");
    }

    #[tokio::test]
    async fn test_per_session_reuses_token_across_safe_requests() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        )
        .token_masking(false);
        let router = Router::new().hoop(csrf).get(get_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let token1 = res.take_string().await.unwrap();
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();
        let cookie_header = cookie.to_string();

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .add_header("cookie", cookie_header, true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let token2 = res.take_string().await.unwrap();

        assert_eq!(token1, token2);
    }

    #[tokio::test]
    async fn test_per_request_rotates_token_across_safe_requests() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        )
        .token_masking(false)
        .rotation_policy(CsrfRotationPolicy::PerRequest);
        let router = Router::new().hoop(csrf).get(get_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let token1 = res.take_string().await.unwrap();
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();
        let cookie_header = cookie.to_string();

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .add_header("cookie", cookie_header, true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let token2 = res.take_string().await.unwrap();
        let rotated_cookie = res.cookie("__Host-salvo.csrf").unwrap();
        let rotated_token = rotated_cookie.value().split_once('.').unwrap().0;

        assert_ne!(token1, token2);
        assert_eq!(token2, rotated_token);
    }

    #[tokio::test]
    async fn test_per_request_rotates_token_after_successful_unsafe_request() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        )
        .token_masking(false)
        .rotation_policy(CsrfRotationPolicy::PerRequest);
        let router = Router::new().hoop(csrf).get(get_index).post(post_token);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let token1 = res.take_string().await.unwrap();
        let cookie1 = res.cookie("__Host-salvo.csrf").unwrap();
        let cookie1_header = cookie1.to_string();

        let mut res = TestClient::post("http://127.0.0.1:5801")
            .add_header("x-csrf-token", token1.clone(), true)
            .add_header("cookie", cookie1_header, true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let token2 = res.take_string().await.unwrap();
        let cookie2 = res.cookie("__Host-salvo.csrf").unwrap();
        let cookie2_header = cookie2.to_string();
        let rotated_token = cookie2.value().split_once('.').unwrap().0;

        assert_ne!(token1, token2);
        assert_eq!(token2, rotated_token);

        let res = TestClient::post("http://127.0.0.1:5801")
            .add_header("x-csrf-token", token1, true)
            .add_header("cookie", cookie2_header.clone(), true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let mut res = TestClient::post("http://127.0.0.1:5801")
            .add_header("x-csrf-token", token2.clone(), true)
            .add_header("cookie", cookie2_header, true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let token3 = res.take_string().await.unwrap();

        assert_ne!(token2, token3);
    }

    #[tokio::test]
    async fn test_validates_token_in_header() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let csrf_token = res.take_string().await.unwrap();
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let mut res = TestClient::post("http://127.0.0.1:5801")
            .add_header("x-csrf-token", csrf_token, true)
            .add_header("cookie", cookie.to_string(), true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert_eq!(res.take_string().await.unwrap(), "POST");
    }

    #[tokio::test]
    async fn test_custom_skipper_bypasses_csrf_validation() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        )
        .skipper(|req: &mut Request, _depot: &Depot| *req.method() == Method::POST);
        let router = Router::new().hoop(csrf).post(post_index);

        let mut res = TestClient::post("http://127.0.0.1:5801").send(router).await;

        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert_eq!(res.take_string().await.unwrap(), "POST");
    }

    #[tokio::test]
    async fn test_validates_token_in_custom_header() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-mycsrf-header"),
        );
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let csrf_token = res.take_string().await.unwrap();
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let mut res = TestClient::post("http://127.0.0.1:5801")
            .add_header("x-mycsrf-header", csrf_token, true)
            .add_header("cookie", cookie.to_string(), true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert_eq!(res.take_string().await.unwrap(), "POST");
    }

    #[tokio::test]
    async fn test_validates_token_in_query() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let csrf_token = res.take_string().await.unwrap();
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let mut res = TestClient::post("http://127.0.0.1:5801?a=1&b=2")
            .add_header("csrf-token", csrf_token, true)
            .add_header("cookie", cookie.to_string(), true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert_eq!(res.take_string().await.unwrap(), "POST");
    }
    #[cfg(feature = "hmac-cipher")]
    #[tokio::test]
    async fn test_validates_token_in_alternate_query() {
        let csrf = Csrf::new(
            HmacCipher::new(*b"01234567012345670123456701234567"),
            CookieStore::new(),
            HeaderFinder::new("my-csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let csrf_token = res.take_string().await.unwrap();
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let mut res = TestClient::post("http://127.0.0.1:5801?a=1&b=2")
            .add_header("my-csrf-token", csrf_token, true)
            .add_header("cookie", cookie.to_string(), true)
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert_eq!(res.take_string().await.unwrap(), "POST");
    }

    #[cfg(feature = "hmac-cipher")]
    #[tokio::test]
    async fn test_validates_token_in_form() {
        let csrf = Csrf::new(
            HmacCipher::new(*b"01234567012345670123456701234567"),
            CookieStore::new(),
            FormFinder::new("csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let csrf_token = res.take_string().await.unwrap();
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let mut res = TestClient::post("http://127.0.0.1:5801")
            .add_header("cookie", cookie.to_string(), true)
            .form(&[("a", "1"), ("csrf-token", &*csrf_token), ("b", "2")])
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert_eq!(res.take_string().await.unwrap(), "POST");
    }
    #[cfg(feature = "bcrypt-cipher")]
    #[tokio::test]
    async fn test_validates_token_in_alternate_form() {
        let csrf = bcrypt_cookie_csrf([9u8; 32], FormFinder::new("my-csrf-token"));
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let csrf_token = res.take_string().await.unwrap();
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);
        let mut res = TestClient::post("http://127.0.0.1:5801")
            .add_header("cookie", cookie.to_string(), true)
            .form(&[("a", "1"), ("my-csrf-token", &*csrf_token), ("b", "2")])
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        assert_eq!(res.take_string().await.unwrap(), "POST");
    }

    #[tokio::test]
    async fn test_rejects_short_token() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let res = TestClient::post("http://127.0.0.1:5801")
            .add_header("x-csrf-token", "aGVsbG8=", true)
            .add_header(
                "cookie",
                cookie.to_string().split_once('.').unwrap().0,
                true,
            )
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_rejects_invalid_base64_token() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);

        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let res = TestClient::post("http://127.0.0.1:5801")
            .add_header("x-csrf-token", "aGVsbG8", true)
            .add_header(
                "cookie",
                cookie.to_string().split_once('.').unwrap().0,
                true,
            )
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_rejects_mismatched_token() {
        let csrf = Csrf::new(
            TestCipher::default(),
            CookieStore::new(),
            HeaderFinder::new("x-csrf-token"),
        );
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let csrf_token = res.take_string().await.unwrap();

        let res = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::OK);
        let cookie = res.cookie("__Host-salvo.csrf").unwrap();

        let res = TestClient::post("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);

        let res = TestClient::post("http://127.0.0.1:5801")
            .add_header("x-csrf-token", csrf_token, true)
            .add_header(
                "cookie",
                cookie.to_string().split_once('.').unwrap().0,
                true,
            )
            .send(&service)
            .await;
        assert_eq!(res.status_code.unwrap(), StatusCode::FORBIDDEN);
    }

    #[cfg(feature = "hmac-cipher")]
    #[tokio::test]
    async fn token_masking_randomizes_each_response_and_accepts_multiple_tabs() {
        let csrf = hmac_cookie_csrf([7u8; 32], HeaderFinder::new("x-csrf-token"));
        let router = Router::new().hoop(csrf).get(get_index).post(post_index);
        let service = Service::new(router);

        let mut first = TestClient::get("http://127.0.0.1:5801")
            .send(&service)
            .await;
        assert_eq!(first.status_code, Some(StatusCode::OK));
        let cookie_pair = first
            .cookie("__Host-salvo.csrf")
            .unwrap()
            .to_string()
            .split_once(';')
            .unwrap()
            .0
            .to_owned();
        let raw_secret = cookie_pair
            .split_once('=')
            .unwrap()
            .1
            .split_once('.')
            .unwrap()
            .0
            .to_owned();
        let masked_tab_1 = first.take_string().await.unwrap();
        assert!(masked_tab_1.starts_with("m."));
        assert_ne!(masked_tab_1, raw_secret);

        let mut second = TestClient::get("http://127.0.0.1:5801")
            .add_header("cookie", &cookie_pair, true)
            .send(&service)
            .await;
        assert_eq!(second.status_code, Some(StatusCode::OK));
        let masked_tab_2 = second.take_string().await.unwrap();
        assert!(masked_tab_2.starts_with("m."));
        assert_ne!(
            masked_tab_1, masked_tab_2,
            "each response must use a fresh pad"
        );

        // Both masked tokens remain valid under PerSession rotation.
        for masked in [&masked_tab_1, &masked_tab_2] {
            let res = TestClient::post("http://127.0.0.1:5801")
                .add_header("cookie", &cookie_pair, true)
                .add_header("x-csrf-token", masked, true)
                .send(&service)
                .await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
        }

        // Unmasked raw token and tampered masked token are rejected when masking is active.
        let unmasked = TestClient::post("http://127.0.0.1:5801")
            .add_header("cookie", &cookie_pair, true)
            .add_header("x-csrf-token", &raw_secret, true)
            .send(&service)
            .await;
        assert_eq!(unmasked.status_code, Some(StatusCode::FORBIDDEN));

        let mut tampered = masked_tab_1.into_bytes();
        let last = tampered.last_mut().unwrap();
        *last = if *last == b'A' { b'B' } else { b'A' };
        let tampered_res = TestClient::post("http://127.0.0.1:5801")
            .add_header("cookie", &cookie_pair, true)
            .add_header("x-csrf-token", String::from_utf8(tampered).unwrap(), true)
            .send(&service)
            .await;
        assert_eq!(tampered_res.status_code, Some(StatusCode::FORBIDDEN));
    }

    #[test]
    fn test_constant_time_eq_and_verify_masked_csrf_token() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"secret-token", b"secret"));
        assert!(constant_time_eq(b"", b""));

        let cipher = TestCipher::default();
        let raw = "secret-token-value";
        let masked = mask_csrf_token(&cipher, raw);
        assert!(verify_masked_csrf_token(&masked, raw));
        assert!(!verify_masked_csrf_token(&masked, "secret-token-other"));
        assert!(!verify_masked_csrf_token(&masked, "short"));
        assert!(!verify_masked_csrf_token(raw, raw));
        assert!(!verify_masked_csrf_token("m.not-valid-b64!!!", raw));
    }

    #[test]
    fn protect_query_requires_csrf_on_query_method() {
        use salvo_core::http::Method;

        struct NoopStore;
        impl CsrfStore for NoopStore {
            type Error = std::convert::Infallible;
            async fn load<C: CsrfCipher>(
                &self,
                _req: &mut Request,
                _depot: &mut Depot,
                _cipher: &C,
            ) -> Option<(String, String)> {
                None
            }
            async fn save(
                &self,
                _req: &mut Request,
                _depot: &mut Depot,
                _res: &mut Response,
                _token: &str,
                _proof: &str,
            ) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let csrf = Csrf::new(
            TestCipher::default(),
            NoopStore,
            HeaderFinder::new("x-csrf"),
        )
        .protect_query();
        let depot = Depot::new();
        for safe in [Method::GET, Method::HEAD, Method::OPTIONS, Method::TRACE] {
            let mut req = Request::new();
            *req.method_mut() = safe;
            assert!(csrf.skipper.skipped(&mut req, &depot));
        }
        for protected in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::QUERY,
        ] {
            let mut req = Request::new();
            *req.method_mut() = protected.clone();
            assert!(
                !csrf.skipper.skipped(&mut req, &depot),
                "method {protected} must require CSRF when protect_query() is enabled"
            );
        }
    }
}
