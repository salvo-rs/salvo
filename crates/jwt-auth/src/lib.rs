#![cfg_attr(test, allow(clippy::unwrap_used))]
//! Provides JWT (JSON Web Token) authentication support for the Salvo web framework.
//!
//! This crate helps you implement JWT-based authentication in your Salvo web applications.
//! It offers flexible token extraction from various sources (headers, query parameters, cookies,
//! etc.) and multiple decoding strategies.
//!
//! # Features
//!
//! - Extract JWT tokens from multiple sources (headers, query parameters, cookies, forms)
//! - Configurable token validation
//! - OpenID Connect support (behind the `oidc` feature flag)
//! - Seamless integration with Salvo's middleware system
//!
//! # Crypto Providers
//!
//! Enable exactly one provider feature in normal builds: `aws-lc-rs` (the
//! default) or `ring` for RustCrypto. If dependency feature unification enables
//! both providers, call [`install_crypto_provider`] at the start of `main`,
//! before any JWT operation. This includes validation performed internally by
//! [`JwtAuth`], [`ConstDecoder`], or `OidcDecoder`, as well
//! as direct `jsonwebtoken` encode or decode calls.
//!
//! # Security Considerations
//!
//! This crate uses jsonwebtoken 12. Raw HMAC secret constructors, including
//! [`ConstDecoder::from_secret`], now return a `Result` and reject empty secrets.
//! Handle this result when upgrading, for example with
//! `ConstDecoder::from_secret(secret)?`. The `ring` feature selects the
//! RustCrypto backend; `aws-lc-rs` selects AWS-LC.
//!
//! **Warning: avoid passing JWT tokens in URL query parameters in production.**
//!
//! While this crate supports extracting tokens from query parameters (via [`QueryFinder`]),
//! this method has significant security risks:
//!
//! - **Browser history exposure**: URLs with tokens are stored in browser history
//! - **Server logs**: Tokens may be logged in web server access logs
//! - **Referer header leakage**: Tokens can leak to third-party sites via the Referer header
//! - **Shoulder surfing**: Tokens are visible in the address bar
//!
//! **Recommended alternatives:**
//! - Use [`HeaderFinder`] with the `Authorization: Bearer <token>` header (recommended)
//! - Use [`CookieFinder`] with `HttpOnly` and `Secure` cookie flags
//!
//! The example below uses the Authorization header via [`HeaderFinder`].
//!
//! # Example:
//!
//! ```no_run
//! use jsonwebtoken::{self, EncodingKey};
//! use salvo::http::{Method, StatusError};
//! use salvo::jwt_auth::{ConstDecoder, HeaderFinder, install_crypto_provider};
//! use salvo::prelude::*;
//! use serde::{Deserialize, Serialize};
//! use jiff::{SignedDuration, Timestamp};
//!
//! const SECRET_KEY: &str = "YOUR_SECRET_KEY"; // In production, use a secure key management solution
//!
//! #[derive(Serialize, Deserialize, Clone, Debug)]
//! pub struct JwtClaims {
//!     username: String,
//!     exp: i64,
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     install_crypto_provider()
//!         .expect("install the JWT crypto provider before first use");
//!
//!     let auth_handler: JwtAuth<JwtClaims, _> = JwtAuth::new(ConstDecoder::from_secret(SECRET_KEY.as_bytes()).unwrap())
//!         .finders(vec![Box::new(HeaderFinder::new())])
//!         .force_passed(true);
//!
//!     let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
//!     Server::new(acceptor)
//!         .serve(Router::with_hoop(auth_handler).goal(index))
//!         .await;
//! }
//! #[handler]
//! async fn index(req: &mut Request, depot: &mut Depot, res: &mut Response) -> anyhow::Result<()> {
//!     if req.method() == Method::POST {
//!         let (username, password) = (
//!             req.form::<String>("username").await.unwrap_or_default(),
//!             req.form::<String>("password").await.unwrap_or_default(),
//!         );
//!         if !validate(&username, &password) {
//!             res.render(Text::Html(LOGIN_HTML));
//!             return Ok(());
//!         }
//!         let exp = Timestamp::now() + SignedDuration::from_hours(14 * 24);
//!         let claim = JwtClaims {
//!             username,
//!             exp: exp.as_second(),
//!         };
//!         let token = jsonwebtoken::encode(
//!             &jsonwebtoken::Header::default(),
//!             &claim,
//!             &EncodingKey::from_secret(SECRET_KEY.as_bytes()).unwrap(),
//!         )?;
//!         res.render(Text::Plain(format!(
//!             "Use this token as `Authorization: Bearer {token}`"
//!         )));
//!     } else {
//!         match depot.jwt_auth_state() {
//!             JwtAuthState::Authorized => {
//!                 let data = depot.jwt_auth_data::<JwtClaims>().unwrap();
//!                 res.render(Text::Plain(format!(
//!                     "Hi {}, you have logged in successfully!",
//!                     data.claims.username
//!                 )));
//!             }
//!             JwtAuthState::Unauthorized => {
//!                 res.render(Text::Html(LOGIN_HTML));
//!             }
//!             JwtAuthState::Forbidden => {
//!                 res.render(StatusError::forbidden());
//!             }
//!         }
//!     }
//!     Ok(())
//! }
//!
//! fn validate(username: &str, password: &str) -> bool {
//!     // In a real application, use secure password verification
//!     username == "root" && password == "pwd"
//! }
//!
//! static LOGIN_HTML: &str = r#"<!DOCTYPE html>
//! <html>
//!     <head>
//!         <title>JWT Auth Demo</title>
//!     </head>
//!     <body>
//!         <h1>JWT Auth</h1>
//!         <form action="/" method="post">
//!         <label for="username"><b>Username</b></label>
//!         <input type="text" placeholder="Enter Username" name="username" required>
//!
//!         <label for="password"><b>Password</b></label>
//!         <input type="password" placeholder="Enter Password" name="password" required>
//!
//!         <button type="submit">Login</button>
//!     </form>
//!     </body>
//! </html>
//! "#;
//! ```

#![doc(html_favicon_url = "https://salvo.rs/favicon-32x32.png")]
#![doc(html_logo_url = "https://salvo.rs/images/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))]
compile_error!(
    "salvo-jwt-auth requires a crypto provider; enable either the `aws-lc-rs` (default) or `ring` feature"
);

use std::fmt::{self, Debug, Formatter};
use std::marker::PhantomData;

#[doc(no_inline)]
pub use jsonwebtoken::{
    Algorithm, DecodingKey, TokenData, Validation, decode, errors::Error as JwtError,
};
#[cfg(feature = "oidc")]
use salvo_core::http::StatusCode;
use salvo_core::http::{Method, Request, Response, StatusError};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};
use serde::de::DeserializeOwned;
use thiserror::Error;

/// Installs the crypto provider selected by this crate for the current process.
///
/// Call this at the start of `main`, before any JWT operation, when dependency
/// feature unification enables both JWT provider backends. This includes token
/// validation performed internally by [`JwtAuth`], [`ConstDecoder`], or
/// `OidcDecoder`, not only direct `jsonwebtoken` calls.
/// AWS-LC takes precedence when both this crate's provider features are enabled.
///
/// Applications that install a custom [`jsonwebtoken::crypto::CryptoProvider`]
/// should do that instead and must not call this function afterwards.
///
/// # Errors
///
/// Returns the provider this function attempted to install if a process-wide
/// provider was already installed or initialized. Since `jsonwebtoken` only
/// permits one installation, an error means this function was not called early
/// enough or another provider was intentionally installed first.
pub fn install_crypto_provider() -> Result<(), &'static jsonwebtoken::crypto::CryptoProvider> {
    #[cfg(feature = "aws-lc-rs")]
    {
        jsonwebtoken::crypto::aws_lc::DEFAULT_PROVIDER.install_default()
    }
    #[cfg(all(not(feature = "aws-lc-rs"), feature = "ring"))]
    {
        jsonwebtoken::crypto::rust_crypto::DEFAULT_PROVIDER.install_default()
    }
    #[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))]
    unreachable!("a crypto provider feature is required")
}

mod finder;
pub use finder::{CookieFinder, FormFinder, HeaderFinder, JwtTokenFinder, QueryFinder};

mod decoder;
pub use decoder::{ConstDecoder, JwtAuthDecoder};
use salvo_core::cfg_feature;

cfg_feature! {
    #![feature = "oidc"]
    pub mod oidc;
    pub use oidc::OidcDecoder;
}

/// key used to insert auth decoded data to depot.
pub const JWT_AUTH_DATA_KEY: &str = "::salvo::jwt_auth::auth_data";
/// key used to insert auth state data to depot.
pub const JWT_AUTH_STATE_KEY: &str = "::salvo::jwt_auth::auth_state";
/// key used to insert auth token data to depot.
pub const JWT_AUTH_TOKEN_KEY: &str = "::salvo::jwt_auth::auth_token";
/// key used to insert auth error to depot.
pub const JWT_AUTH_ERROR_KEY: &str = "::salvo::jwt_auth::auth_error";

const STANDARD_METHODS: [Method; 10] = [
    Method::GET,
    Method::POST,
    Method::PUT,
    Method::DELETE,
    Method::HEAD,
    Method::OPTIONS,
    Method::CONNECT,
    Method::PATCH,
    Method::TRACE,
    Method::QUERY,
];

/// JwtAuthError
#[derive(Debug, Error)]
pub enum JwtAuthError {
    /// HTTP client error
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("ClientError")]
    ClientError(#[from] hyper_util::client::legacy::Error),

    /// Error occurred in hyper.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("HyperError")]
    Hyper(#[from] salvo_core::hyper::Error),

    /// InvalidUri
    #[error("InvalidUri")]
    InvalidUri(#[from] salvo_core::http::uri::InvalidUri),
    /// Serde error
    #[error("Serde error")]
    SerdeError(#[from] serde_json::Error),
    /// Failed to discover OIDC configuration
    #[error("Failed to discover OIDC configuration")]
    DiscoverError,
    /// Failed to load native root certificates for the default OIDC HTTP client
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("Failed to load native root certificates for OIDC HTTP client: {0}")]
    NativeRootCerts(String),
    /// OIDC endpoint returned a non-success HTTP status.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("OIDC endpoint returned non-success status: {0}")]
    OidcHttpStatus(StatusCode),
    /// OIDC endpoint took too long to respond.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("OIDC endpoint request timed out")]
    OidcHttpTimeout,
    /// OIDC response body could not be read.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("OIDC response body read failed: {0}")]
    OidcBodyRead(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// OIDC response body exceeded the configured limit.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("OIDC response exceeded {0} bytes")]
    OidcResponseTooLarge(usize),
    /// OIDC audience must be configured.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("OIDC audience must be configured")]
    MissingOidcAudience,
    /// OIDC endpoint resolved to or specified a non-global IP address blocked by SSRF policy.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("OIDC endpoint address rejected by non-global IP policy: {0}")]
    DisallowedOidcAddress(String),
    /// Custom OIDC `http_client` cannot be combined with `reject_non_global_ips(true)`.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[error("custom OIDC http_client cannot be combined with reject_non_global_ips(true)")]
    IncompatibleOidcClientConfig,
    /// Decoding of JWKS error
    #[error("Decoding of JWKS error")]
    DecodeError(#[from] base64::DecodeError),
    /// JWK has missing or unsupported verification parameters.
    #[error("JWK has missing or unsupported verification parameters")]
    InvalidJwk,
    /// Issuer URL invalid
    #[error("Issuer URL invalid")]
    IssuerParseError,
    /// Failure of validating the token. See [jsonwebtoken::errors::ErrorKind] for possible reasons
    /// this value could be returned Would typically result in a 401 HTTP Status code
    #[error("JWT Is Invalid")]
    ValidationFailed(#[from] jsonwebtoken::errors::Error),
    /// Failure to re-validate the JWKS.
    /// Would typically result in a 401 or 500 status code depending on preference
    #[error("Token was unable to be validated due to cache expiration")]
    CacheError,
    /// Token did not contain a kid in its header and would be impossible to validate
    /// Would typically result in a 401 HTTP Status code
    #[error("Token did not contain a KID field")]
    MissingKid,
}

impl JwtAuthError {
    /// Returns `true` when validation failed due to a transient OIDC discovery or JWKS
    /// upstream transport/server failure rather than a malformed or rejected token.
    ///
    /// Applications using [`JwtAuth::force_passed`] can inspect this via
    /// [`JwtAuthDepotExt::jwt_auth_error_typed`] to return `503 Service Unavailable`
    /// instead of `401 Unauthorized` when desired.
    #[cfg(feature = "oidc")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oidc")))]
    #[must_use]
    pub fn is_transient_upstream_error(&self) -> bool {
        match self {
            Self::ClientError(err) => !oidc::has_disallowed_address_cause(err),
            Self::Hyper(_) | Self::OidcHttpTimeout | Self::OidcBodyRead(_) => true,
            Self::OidcHttpStatus(status) => {
                status.is_server_error() || *status == StatusCode::TOO_MANY_REQUESTS
            }
            _ => false,
        }
    }
}

/// Possible states of JWT authentication.
///
/// The middleware sets this state in the depot after processing a request.
/// You can access it via `depot.jwt_auth_state()`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum JwtAuthState {
    /// Authentication was successful and the token was valid.
    Authorized,
    /// No token was provided in the request.
    /// Usually results in a 401 Unauthorized response unless `force_passed` is true.
    Unauthorized,
    /// A token was provided but it failed validation.
    /// Results in a 401 Unauthorized response unless `force_passed` is true.
    /// The name is retained for compatibility; this is failed authentication,
    /// rather than an authenticated identity lacking permission.
    Forbidden,
}

/// Extension trait for accessing JWT authentication data from the depot.
///
/// This trait provides convenient methods to retrieve JWT authentication information
/// that was previously stored in the depot by the `JwtAuth` middleware.
pub trait JwtAuthDepotExt {
    /// Gets the JWT token string from the depot.
    fn jwt_auth_token(&self) -> Option<&str>;

    /// Gets the decoded JWT claims data from the depot.
    ///
    /// The generic parameter `C` should be the same type used when configuring the `JwtAuth`
    /// middleware.
    fn jwt_auth_data<C>(&self) -> Option<&TokenData<C>>
    where
        C: DeserializeOwned + Send + Sync + 'static;

    /// Gets the current JWT authentication state from the depot.
    ///
    /// Returns `JwtAuthState::Unauthorized` if no state is present in the depot.
    fn jwt_auth_state(&self) -> JwtAuthState;

    /// Gets a `jsonwebtoken` error from [`ConstDecoder`]. For OIDC or a custom
    /// decoder, use [`Self::jwt_auth_error_typed`] with its error type.
    fn jwt_auth_error(&self) -> Option<&JwtError>;

    /// Gets the error type declared by the configured decoder.
    fn jwt_auth_error_typed<E: std::error::Error + Send + Sync + 'static>(&self) -> Option<&E>;
}

impl JwtAuthDepotExt for Depot {
    #[inline]
    fn jwt_auth_token(&self) -> Option<&str> {
        self.get::<String>(JWT_AUTH_TOKEN_KEY).map(|v| &**v).ok()
    }

    #[inline]
    fn jwt_auth_data<C>(&self) -> Option<&TokenData<C>>
    where
        C: DeserializeOwned + Send + Sync + 'static,
    {
        self.get(JWT_AUTH_DATA_KEY).ok()
    }

    #[inline]
    fn jwt_auth_state(&self) -> JwtAuthState {
        self.get(JWT_AUTH_STATE_KEY)
            .ok()
            .cloned()
            .unwrap_or(JwtAuthState::Unauthorized)
    }

    #[inline]
    fn jwt_auth_error(&self) -> Option<&JwtError> {
        self.get(JWT_AUTH_ERROR_KEY).ok()
    }

    fn jwt_auth_error_typed<E: std::error::Error + Send + Sync + 'static>(&self) -> Option<&E> {
        self.get(JWT_AUTH_ERROR_KEY).ok()
    }
}

/// JWT Authentication middleware for Salvo.
///
/// `JwtAuth` extracts and validates JWT tokens from incoming requests based on the configured
/// token finders and decoder. If valid, it stores the decoded data in the depot for later use.
/// Each execution replaces the previous JWT authentication result, including claims,
/// token and error. Multiple instances in one chain share this result; copy any outer
/// identity to an application-specific depot key before running another instance.
///
/// # Type Parameters
///
/// * `C` - The claims type that will be deserialized from the JWT payload.
/// * `D` - The decoder implementation used to validate and decode the JWT token.
#[non_exhaustive]
pub struct JwtAuth<C, D> {
    /// When set to `true`, the middleware will allow the request to proceed even if
    /// authentication fails, storing only the authentication state in the depot.
    ///
    /// When set to `false` (default), requests with invalid or missing tokens will be
    /// immediately rejected with appropriate status codes.
    pub force_passed: bool,
    _claims: PhantomData<C>,
    /// The decoder used to validate and decode the JWT token.
    pub decoder: D,
    /// A list of token finders that will be used to extract the token from the request.
    /// Finders are tried in order until one returns a token.
    pub finders: Vec<Box<dyn JwtTokenFinder>>,
}
impl<C, D> Debug for JwtAuth<C, D>
where
    C: DeserializeOwned + Send + Sync + 'static,
    D: JwtAuthDecoder + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("JwtAuth")
            .field("force_passed", &self.force_passed)
            .finish()
    }
}

impl<C, D> JwtAuth<C, D>
where
    C: DeserializeOwned + Send + Sync + 'static,
    D: JwtAuthDecoder + Send + Sync + 'static,
{
    /// Creates a new `JwtAuth`.
    #[inline]
    #[must_use]
    pub fn new(decoder: D) -> Self {
        Self {
            force_passed: false,
            decoder,
            _claims: PhantomData::<C>,
            finders: vec![Box::new(HeaderFinder::new())],
        }
    }
    /// Sets force_passed value and return Self.
    #[inline]
    #[must_use]
    pub fn force_passed(mut self, force_passed: bool) -> Self {
        self.force_passed = force_passed;
        self
    }

    /// Get decoder mutable reference.
    #[inline]
    pub fn decoder_mut(&mut self) -> &mut D {
        &mut self.decoder
    }

    /// Gets a mutable reference to the extractor list.
    #[inline]
    pub fn finders_mut(&mut self) -> &mut Vec<Box<dyn JwtTokenFinder>> {
        &mut self.finders
    }
    /// Sets extractor list with new value and return Self.
    #[inline]
    #[must_use]
    pub fn finders(mut self, finders: Vec<Box<dyn JwtTokenFinder>>) -> Self {
        self.finders = finders;
        self
    }

    async fn find_token(&self, req: &mut Request) -> Option<String> {
        for finder in &self.finders {
            if let Some(token) = finder.find_token(req).await {
                return Some(token);
            }
        }
        None
    }
}

#[async_trait]
impl<C, D> Handler for JwtAuth<C, D>
where
    C: DeserializeOwned + Clone + Send + Sync + 'static,
    D: JwtAuthDecoder + Send + Sync + 'static,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        // Authentication state belongs to this attempt. Remove values without
        // downcasting: a previous instance may have used another claims/error type.
        for key in [
            JWT_AUTH_DATA_KEY,
            JWT_AUTH_STATE_KEY,
            JWT_AUTH_TOKEN_KEY,
            JWT_AUTH_ERROR_KEY,
        ] {
            depot.remove(key);
        }
        let token = self.find_token(req).await;
        if let Some(token) = token {
            match self.decoder.decode::<C>(&token, depot).await {
                Ok(data) => {
                    depot.insert(JWT_AUTH_DATA_KEY, data);
                    depot.insert(JWT_AUTH_STATE_KEY, JwtAuthState::Authorized);
                    depot.insert(JWT_AUTH_TOKEN_KEY, token);
                }
                Err(e) => {
                    tracing::info!(error = ?e, "jwt auth error");
                    let transient = D::is_transient_error(&e);
                    depot.insert(JWT_AUTH_STATE_KEY, JwtAuthState::Forbidden);
                    depot.insert(JWT_AUTH_ERROR_KEY, e);
                    if !self.force_passed {
                        if transient {
                            res.render(StatusError::service_unavailable());
                        } else {
                            res.render(StatusError::unauthorized());
                            res.add_header(
                                "www-authenticate",
                                "Bearer error=\"invalid_token\"",
                                true,
                            )
                            .expect("static Bearer challenge is valid");
                        }
                        ctrl.skip_rest();
                    }
                }
            }
        } else {
            depot.insert(JWT_AUTH_STATE_KEY, JwtAuthState::Unauthorized);
            if !self.force_passed {
                res.render(StatusError::unauthorized());
                res.add_header("www-authenticate", "Bearer", true)
                    .expect("static Bearer challenge is valid");
                ctrl.skip_rest();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};
    use jsonwebtoken::EncodingKey;
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};
    use serde::{Deserialize, Serialize};

    use super::*;

    #[derive(Serialize, Deserialize, Clone, Debug)]
    struct JwtClaims {
        user: String,
        exp: i64,
    }

    fn encode_test_token<T: Serialize>(claims: &T, key: &EncodingKey) -> String {
        let _ = install_crypto_provider();
        jsonwebtoken::encode(&jsonwebtoken::Header::default(), claims, key).unwrap()
    }

    fn create_test_token(secret: &[u8], exp_days: i64) -> String {
        let claim = JwtClaims {
            user: "test_user".into(),
            exp: (Timestamp::now() + SignedDuration::from_hours(exp_days * 24)).as_second(),
        };
        encode_test_token(&claim, &EncodingKey::from_secret(secret).unwrap())
    }

    #[tokio::test]
    async fn blank_token_does_not_hide_a_later_finder() {
        #[handler]
        async fn hello() -> &'static str {
            "hello"
        }

        let auth: JwtAuth<JwtClaims, _> =
            JwtAuth::new(ConstDecoder::from_secret(b"secret").unwrap()).finders(vec![
                Box::new(QueryFinder::new("jwt")),
                Box::new(CookieFinder::new("jwt")),
                Box::new(HeaderFinder::new()),
            ]);
        let service = Service::new(Router::new().hoop(auth).goal(hello));
        let token = create_test_token(b"secret", 1);

        for (url, cookie, bearer, expected) in [
            ("http://localhost/", None, true, StatusCode::OK),
            ("http://localhost/?jwt=", None, true, StatusCode::OK),
            ("http://localhost/", Some("jwt="), true, StatusCode::OK),
            // Without any token the request is unauthenticated, not forbidden.
            (
                "http://localhost/?jwt=",
                None,
                false,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "http://localhost/",
                Some("jwt="),
                false,
                StatusCode::UNAUTHORIZED,
            ),
            ("http://localhost/", None, false, StatusCode::UNAUTHORIZED),
            // A non-blank value is still a token and is not retried elsewhere.
            (
                "http://localhost/?jwt=invalid",
                None,
                true,
                StatusCode::UNAUTHORIZED,
            ),
        ] {
            let mut request = TestClient::get(url);
            if let Some(cookie) = cookie {
                request = request.add_header("cookie", cookie, true);
            }
            if bearer {
                request = request.add_header("authorization", format!("Bearer {token}"), true);
            }
            assert_eq!(
                request.send(&service).await.status_code,
                Some(expected),
                "{url} cookie={cookie:?} bearer={bearer}"
            );
        }
    }

    #[tokio::test]
    async fn repeated_authentication_replaces_all_depot_state() {
        #[handler]
        async fn inspect(depot: &mut Depot) -> String {
            serde_json::json!({
                "state": format!("{:?}", depot.jwt_auth_state()),
                "has_data": depot.jwt_auth_data::<JwtClaims>().is_some(),
                "has_token": depot.jwt_auth_token().is_some(),
                "has_error": depot.jwt_auth_error().is_some(),
            })
            .to_string()
        }

        let outer: JwtAuth<JwtClaims, _> =
            JwtAuth::new(ConstDecoder::from_secret(b"outer").unwrap())
                .finders(vec![Box::new(
                    HeaderFinder::new().header_names(vec!["x-outer-token".parse().unwrap()]),
                )])
                .force_passed(true);
        let inner: JwtAuth<JwtClaims, _> =
            JwtAuth::new(ConstDecoder::from_secret(b"inner").unwrap())
                .finders(vec![Box::new(
                    HeaderFinder::new().header_names(vec!["x-inner-token".parse().unwrap()]),
                )])
                .force_passed(true);
        let service = Service::new(Router::new().hoop(outer).hoop(inner).goal(inspect));
        let outer_token = create_test_token(b"outer", 1);
        let inner_token = create_test_token(b"inner", 1);

        for (outer, inner, state, has_data, has_error) in [
            (Some(&outer_token), None, "Unauthorized", false, false),
            (
                Some(&outer_token),
                Some(&outer_token),
                "Forbidden",
                false,
                true,
            ),
            (
                Some(&inner_token),
                Some(&inner_token),
                "Authorized",
                true,
                false,
            ),
            (Some(&inner_token), None, "Unauthorized", false, false),
            (None, Some(&inner_token), "Authorized", true, false),
            (
                Some(&outer_token),
                Some(&inner_token),
                "Authorized",
                true,
                false,
            ),
        ] {
            let mut request = TestClient::get("http://localhost/");
            if let Some(token) = outer {
                request = request.add_header("x-outer-token", format!("Bearer {token}"), true);
            }
            if let Some(token) = inner {
                request = request.add_header("x-inner-token", format!("Bearer {token}"), true);
            }
            let mut response = request.send(&service).await;
            let body: serde_json::Value =
                serde_json::from_str(&response.take_string().await.unwrap()).unwrap();
            assert_eq!(body["state"], state);
            assert_eq!(body["has_data"], has_data, "{body}");
            assert_eq!(body["has_token"], has_data, "{body}");
            assert_eq!(body["has_error"], has_error, "{body}");
        }
    }

    #[tokio::test]
    async fn repeated_authentication_clears_other_claims_and_error_types() {
        #[derive(Clone, Deserialize)]
        struct OtherClaims {
            #[serde(rename = "user")]
            _user: String,
        }

        #[handler]
        async fn seed_state(depot: &mut Depot) {
            depot.insert(
                JWT_AUTH_DATA_KEY,
                TokenData {
                    header: jsonwebtoken::Header::default(),
                    claims: OtherClaims {
                        _user: "outer".into(),
                    },
                },
            );
            depot.insert(JWT_AUTH_ERROR_KEY, std::io::Error::other("outer error"));
            depot.insert(JWT_AUTH_TOKEN_KEY, "outer token".to_owned());
            depot.insert(JWT_AUTH_STATE_KEY, JwtAuthState::Authorized);
        }
        #[handler]
        async fn inspect(depot: &mut Depot) -> &'static str {
            assert!(!depot.contains_key(JWT_AUTH_DATA_KEY));
            assert!(!depot.contains_key(JWT_AUTH_ERROR_KEY));
            assert!(!depot.contains_key(JWT_AUTH_TOKEN_KEY));
            assert_eq!(depot.jwt_auth_state(), JwtAuthState::Unauthorized);
            "anonymous"
        }

        let auth: JwtAuth<JwtClaims, _> =
            JwtAuth::new(ConstDecoder::from_secret(b"inner").unwrap()).force_passed(true);
        let service = Service::new(Router::new().hoop(seed_state).hoop(auth).goal(inspect));
        let mut response = TestClient::get("http://localhost/").send(&service).await;
        assert_eq!(response.take_string().await.unwrap(), "anonymous");
    }

    // ==================== ConstDecoder Tests ====================

    #[test]
    fn test_const_decoder_new() {
        let key = DecodingKey::from_secret(b"test_secret").unwrap();
        let decoder = ConstDecoder::new(key);
        assert!(format!("{decoder:?}").contains("ConstDecoder"));
    }

    #[test]
    fn test_const_decoder_with_validation() {
        let key = DecodingKey::from_secret(b"test_secret").unwrap();
        let validation = Validation {
            validate_exp: false,
            ..Default::default()
        };
        let decoder = ConstDecoder::with_validation(key, validation);
        assert!(format!("{decoder:?}").contains("ConstDecoder"));
    }

    #[test]
    fn test_const_decoder_from_secret() {
        let decoder = ConstDecoder::from_secret(b"my_secret_key").unwrap();
        assert!(format!("{decoder:?}").contains("ConstDecoder"));
    }

    #[test]
    fn test_const_decoder_from_base64_secret() {
        // Valid base64 encoded secret
        let decoder = ConstDecoder::from_base64_secret("dGVzdF9zZWNyZXQ=");
        assert!(decoder.is_ok());

        // Invalid base64 should fail
        let decoder = ConstDecoder::from_base64_secret("not valid base64!!!");
        assert!(decoder.is_err());
    }

    #[tokio::test]
    async fn test_const_decoder_decode_valid_token() {
        let secret = b"test_secret_key";
        let decoder = ConstDecoder::from_secret(secret).unwrap();
        let token = create_test_token(secret, 1);

        let mut depot = Depot::new();
        let result = decoder.decode::<JwtClaims>(&token, &mut depot).await;
        assert!(result.is_ok());

        let token_data = result.unwrap();
        assert_eq!(token_data.claims.user, "test_user");
    }

    #[tokio::test]
    async fn test_const_decoder_decode_invalid_token() {
        let decoder = ConstDecoder::from_secret(b"correct_secret").unwrap();
        let token = create_test_token(b"wrong_secret", 1);

        let mut depot = Depot::new();
        let result = decoder.decode::<JwtClaims>(&token, &mut depot).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_const_decoder_decode_expired_token() {
        let secret = b"test_secret_key";
        let decoder = ConstDecoder::from_secret(secret).unwrap();
        let token = create_test_token(secret, -1); // Expired

        let mut depot = Depot::new();
        let result = decoder.decode::<JwtClaims>(&token, &mut depot).await;
        assert!(result.is_err());
    }

    // ==================== HeaderFinder Tests ====================

    #[test]
    fn test_header_finder_new() {
        let finder = HeaderFinder::new();
        assert!(finder.allowed_methods.is_none());
        assert_eq!(finder.header_names.len(), 1); // Authorization
    }

    #[tokio::test]
    async fn test_header_finder_allows_query_by_default() {
        let finder = HeaderFinder::new();
        let mut req = TestClient::query("http://local.host/search")
            .add_header("Authorization", "Bearer token", true)
            .build();

        assert_eq!(finder.find_token(&mut req).await.as_deref(), Some("token"));
    }

    #[test]
    fn test_header_finder_allowed_methods() {
        let finder = HeaderFinder::new().allowed_methods(vec![Method::GET, Method::POST]);
        assert_eq!(finder.allowed_methods.as_ref().unwrap().len(), 2);
        assert!(
            finder
                .allowed_methods
                .as_ref()
                .unwrap()
                .contains(&Method::GET)
        );
        assert!(
            finder
                .allowed_methods
                .as_ref()
                .unwrap()
                .contains(&Method::POST)
        );
    }

    #[test]
    fn test_header_finder_header_names() {
        use salvo_core::http::header::HeaderName;
        let custom_header = HeaderName::from_static("x-custom-auth");
        let finder = HeaderFinder::new().header_names(vec![custom_header.clone()]);
        assert_eq!(finder.header_names.len(), 1);
        assert_eq!(finder.header_names[0], custom_header);
    }

    #[test]
    fn test_header_finder_mut_methods() {
        let mut finder = HeaderFinder::new();
        finder.allowed_methods_mut().push(Method::CONNECT);
        finder.header_names_mut().clear();
        assert!(finder.header_names.is_empty());
    }

    // ==================== QueryFinder Tests ====================

    #[test]
    fn test_query_finder_new() {
        let finder = QueryFinder::new("token");
        assert_eq!(finder.query_name, "token");
        assert!(finder.allowed_methods.is_none());
    }

    #[test]
    fn test_query_finder_with_static_str() {
        let finder = QueryFinder::new("access_token");
        assert_eq!(finder.query_name, "access_token");
    }

    #[test]
    fn test_query_finder_with_string() {
        let finder = QueryFinder::new(String::from("jwt"));
        assert_eq!(finder.query_name, "jwt");
    }

    #[test]
    fn test_query_finder_allowed_methods() {
        let finder = QueryFinder::new("token").allowed_methods(vec![Method::GET]);
        assert_eq!(finder.allowed_methods.as_ref().unwrap().len(), 1);
        assert!(
            finder
                .allowed_methods
                .as_ref()
                .unwrap()
                .contains(&Method::GET)
        );
    }

    // ==================== CookieFinder Tests ====================

    #[test]
    fn test_cookie_finder_new() {
        let finder = CookieFinder::new("session");
        assert_eq!(finder.cookie_name, "session");
        assert!(finder.allowed_methods.is_none());
    }

    #[test]
    fn test_cookie_finder_allowed_methods() {
        let finder = CookieFinder::new("jwt").allowed_methods(vec![Method::GET, Method::POST]);
        assert_eq!(finder.allowed_methods.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn test_cookie_finder_mut_methods() {
        let mut finder = CookieFinder::new("token");
        finder.allowed_methods_mut().clear();
        assert!(finder.allowed_methods.as_ref().unwrap().is_empty());
    }

    // ==================== FormFinder Tests ====================

    #[tokio::test]
    async fn multipart_token_parsing_is_opt_in_and_preserves_the_body() {
        let mut req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=B", true)
            .body("--B\r\nContent-Disposition: form-data; name=\"token\"\r\n\r\nvalue\r\n--B--\r\n")
            .build();
        let finder = FormFinder::new("token");
        assert!(finder.find_token(&mut req).await.is_none());
        assert_eq!(
            finder
                .allow_multipart(true)
                .find_token(&mut req)
                .await
                .as_deref(),
            Some("value")
        );
    }

    #[test]
    fn test_form_finder_new() {
        let finder = FormFinder::new("token");
        assert_eq!(finder.field_name, "token");
        assert!(finder.allowed_methods.is_none());
    }

    #[test]
    fn test_form_finder_allowed_methods() {
        let finder = FormFinder::new("access_token").allowed_methods(vec![Method::POST]);
        assert_eq!(finder.allowed_methods.as_ref().unwrap().len(), 1);
        assert!(
            finder
                .allowed_methods
                .as_ref()
                .unwrap()
                .contains(&Method::POST)
        );
    }

    // ==================== JwtAuthState Tests ====================

    #[test]
    fn test_jwt_auth_state_eq() {
        assert_eq!(JwtAuthState::Authorized, JwtAuthState::Authorized);
        assert_eq!(JwtAuthState::Unauthorized, JwtAuthState::Unauthorized);
        assert_eq!(JwtAuthState::Forbidden, JwtAuthState::Forbidden);
        assert_ne!(JwtAuthState::Authorized, JwtAuthState::Forbidden);
    }

    #[test]
    fn test_jwt_auth_state_clone() {
        let state = JwtAuthState::Authorized;
        let cloned = state;
        assert_eq!(state, cloned);
    }

    #[test]
    fn test_jwt_auth_state_debug() {
        assert!(format!("{:?}", JwtAuthState::Authorized).contains("Authorized"));
        assert!(format!("{:?}", JwtAuthState::Unauthorized).contains("Unauthorized"));
        assert!(format!("{:?}", JwtAuthState::Forbidden).contains("Forbidden"));
    }

    // ==================== JwtAuthDepotExt Tests ====================

    #[test]
    fn test_depot_jwt_auth_state_default() {
        let depot = Depot::new();
        assert_eq!(depot.jwt_auth_state(), JwtAuthState::Unauthorized);
    }

    #[test]
    fn test_depot_jwt_auth_token_none() {
        let depot = Depot::new();
        assert!(depot.jwt_auth_token().is_none());
    }

    #[test]
    fn test_depot_jwt_auth_data_none() {
        let depot = Depot::new();
        assert!(depot.jwt_auth_data::<JwtClaims>().is_none());
    }

    #[test]
    fn test_depot_jwt_auth_error_none() {
        let depot = Depot::new();
        assert!(depot.jwt_auth_error().is_none());
    }

    #[test]
    fn test_depot_with_jwt_auth_state() {
        let mut depot = Depot::new();
        depot.insert(JWT_AUTH_STATE_KEY, JwtAuthState::Authorized);
        assert_eq!(depot.jwt_auth_state(), JwtAuthState::Authorized);
    }

    #[test]
    fn test_depot_with_jwt_auth_token() {
        let mut depot = Depot::new();
        depot.insert(JWT_AUTH_TOKEN_KEY, String::from("test_token_value"));
        assert_eq!(depot.jwt_auth_token(), Some("test_token_value"));
    }

    // ==================== JwtAuth Tests ====================

    #[test]
    fn test_jwt_auth_new() {
        let decoder = ConstDecoder::from_secret(b"secret").unwrap();
        let auth: JwtAuth<JwtClaims, _> = JwtAuth::new(decoder);
        assert!(!auth.force_passed);
        assert_eq!(auth.finders.len(), 1); // Default HeaderFinder
    }

    #[test]
    fn test_jwt_auth_force_passed() {
        let decoder = ConstDecoder::from_secret(b"secret").unwrap();
        let auth: JwtAuth<JwtClaims, _> = JwtAuth::new(decoder).force_passed(true);
        assert!(auth.force_passed);
    }

    #[test]
    fn test_jwt_auth_finders() {
        let decoder = ConstDecoder::from_secret(b"secret").unwrap();
        let auth: JwtAuth<JwtClaims, _> = JwtAuth::new(decoder).finders(vec![
            Box::new(HeaderFinder::new()),
            Box::new(QueryFinder::new("token")),
        ]);
        assert_eq!(auth.finders.len(), 2);
    }

    #[test]
    fn test_jwt_auth_finders_mut() {
        let decoder = ConstDecoder::from_secret(b"secret").unwrap();
        let mut auth: JwtAuth<JwtClaims, _> = JwtAuth::new(decoder);
        auth.finders_mut().push(Box::new(CookieFinder::new("jwt")));
        assert_eq!(auth.finders.len(), 2);
    }

    #[test]
    fn test_jwt_auth_decoder_mut() {
        let decoder = ConstDecoder::from_secret(b"secret").unwrap();
        let mut auth: JwtAuth<JwtClaims, _> = JwtAuth::new(decoder);
        let _ = auth.decoder_mut(); // Just verify it compiles and returns
    }

    #[test]
    fn test_jwt_auth_debug() {
        let decoder = ConstDecoder::from_secret(b"secret").unwrap();
        let auth: JwtAuth<JwtClaims, _> = JwtAuth::new(decoder);
        let debug_str = format!("{auth:?}");
        assert!(debug_str.contains("JwtAuth"));
        assert!(debug_str.contains("force_passed"));
    }

    // ==================== Integration Tests ====================

    #[tokio::test]
    async fn test_jwt_auth_header_authorization() {
        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"ABCDEF").unwrap()).finders(vec![
                Box::new(HeaderFinder::new()),
                Box::new(QueryFinder::new("jwt_token")),
                Box::new(CookieFinder::new("jwt_token")),
            ]);

        #[handler]
        async fn hello() -> &'static str {
            "hello"
        }

        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        async fn access(service: &Service, token: &str) -> String {
            TestClient::get("http://127.0.0.1:5801/hello")
                .add_header("Authorization", format!("Bearer {token}"), true)
                .send(service)
                .await
                .take_string()
                .await
                .unwrap()
        }

        let claim = JwtClaims {
            user: "root".into(),
            exp: (Timestamp::now() + SignedDuration::from_hours(24)).as_second(),
        };

        let token = encode_test_token(&claim, &EncodingKey::from_secret(b"ABCDEF").unwrap());
        let content = access(&service, &token).await;
        assert!(content.contains("hello"));

        let content = TestClient::get(format!("http://127.0.0.1:5801/hello?jwt_token={token}"))
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("hello"));
        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header("Cookie", format!("jwt_token={token}"), true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("hello"));

        let token = encode_test_token(&claim, &EncodingKey::from_secret(b"ABCDEFG").unwrap());
        let content = access(&service, &token).await;
        assert!(content.contains("Unauthorized"));
    }

    #[tokio::test]
    async fn test_jwt_auth_unauthorized_no_token() {
        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"SECRET").unwrap());

        #[handler]
        async fn hello() -> &'static str {
            "hello"
        }

        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Unauthorized"));
    }

    #[tokio::test]
    async fn test_jwt_auth_force_passed_no_token() {
        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"SECRET").unwrap()).force_passed(true);

        #[handler]
        async fn hello(depot: &mut Depot) -> String {
            format!("{:?}", depot.jwt_auth_state())
        }

        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Unauthorized"));
    }

    #[tokio::test]
    async fn test_jwt_auth_force_passed_invalid_token() {
        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"SECRET").unwrap()).force_passed(true);

        #[handler]
        async fn hello(depot: &mut Depot) -> String {
            format!("{:?}", depot.jwt_auth_state())
        }

        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header("Authorization", "Bearer invalid_token", true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Forbidden"));
    }

    #[tokio::test]
    async fn test_jwt_auth_depot_data_access() {
        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"SECRET").unwrap());

        #[handler]
        async fn hello(depot: &mut Depot) -> String {
            match depot.jwt_auth_data::<JwtClaims>() {
                Some(data) => format!("user:{}", data.claims.user),
                None => "no_data".to_owned(),
            }
        }

        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        let claim = JwtClaims {
            user: "admin".into(),
            exp: (Timestamp::now() + SignedDuration::from_hours(24)).as_second(),
        };
        let token = encode_test_token(&claim, &EncodingKey::from_secret(b"SECRET").unwrap());

        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header("Authorization", format!("Bearer {token}"), true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("user:admin"));
    }

    #[tokio::test]
    async fn test_jwt_auth_proxy_authorization_header_requires_explicit_opt_in() {
        use salvo_core::http::header::{AUTHORIZATION, PROXY_AUTHORIZATION};

        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"SECRET").unwrap());

        #[handler]
        async fn hello() -> &'static str {
            "hello"
        }

        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        let claim = JwtClaims {
            user: "proxy_user".into(),
            exp: (Timestamp::now() + SignedDuration::from_hours(24)).as_second(),
        };
        let token = encode_test_token(&claim, &EncodingKey::from_secret(b"SECRET").unwrap());

        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header("Proxy-Authorization", format!("Bearer {token}"), true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Unauthorized"));

        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"SECRET").unwrap()).finders(vec![Box::new(
                HeaderFinder::new().header_names(vec![AUTHORIZATION, PROXY_AUTHORIZATION]),
            )]);
        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header("Proxy-Authorization", format!("Bearer {token}"), true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("hello"));
    }

    #[tokio::test]
    async fn test_header_finder_non_bearer_ignored() {
        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"SECRET").unwrap());

        #[handler]
        async fn hello() -> &'static str {
            "hello"
        }

        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        // Basic auth should be ignored
        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header("Authorization", "Basic dXNlcjpwYXNz", true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Unauthorized"));
    }

    #[tokio::test]
    async fn test_header_finder_method_filtering() {
        let auth_handler: JwtAuth<JwtClaims, ConstDecoder> =
            JwtAuth::new(ConstDecoder::from_secret(b"SECRET").unwrap()).finders(vec![Box::new(
                HeaderFinder::new().allowed_methods(vec![Method::POST]),
            )]);

        #[handler]
        async fn hello() -> &'static str {
            "hello"
        }

        let router = Router::new()
            .hoop(auth_handler)
            .push(Router::with_path("hello").get(hello).post(hello));
        let service = Service::new(router);

        let claim = JwtClaims {
            user: "test".into(),
            exp: (Timestamp::now() + SignedDuration::from_hours(24)).as_second(),
        };
        let token = encode_test_token(&claim, &EncodingKey::from_secret(b"SECRET").unwrap());

        // GET should not find token because the method is not allowed.
        let content = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header("Authorization", format!("Bearer {token}"), true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Unauthorized"));

        // POST should find token
        let content = TestClient::post("http://127.0.0.1:5801/hello")
            .add_header("Authorization", format!("Bearer {token}"), true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("hello"));
    }
}
