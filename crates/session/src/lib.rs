#![cfg_attr(test, allow(clippy::unwrap_used))]
//! # Salvo Session Support
//!
//! Salvo's session middleware is built on top of
//! [`saysion`](https://github.com/salvo-rs/saysion).
//!
//! See a complete example: [`session-login`](https://github.com/salvo-rs/salvo/tree/main/examples/session-login)
//!
//! Sessions allow Salvo applications to securely attach data to browser sessions,
//! enabling retrieval and modification of this data on subsequent visits.
//! Session data is typically retained only for the duration of a browser session.
//!
//! ## Stores
//!
//! It is highly recommended to use an external-datastore-backed session storage
//! for production Salvo applications. For a list of currently available session
//! stores, see [the documentation for saysion](https://github.com/salvo-rs/saysion).
//!
//! ## Security
//!
//! While each session store may have different security implications,
//! Salvo's session system works as follows:
//!
//! On each request, Salvo checks for the cookie specified by `cookie_name`
//! in the handler configuration.
//!
//! ### When no cookie is found:
//!
//! 1. A cryptographically random cookie value is generated
//! 2. A cookie is set on the outbound response and signed with an HKDF key derived from the
//!    `secret` provided when creating the SessionHandler
//! 3. The session store uses a SHA256 digest of the cookie value to store the session along with an
//!    optional expiry time
//!
//! ### When a cookie is found:
//!
//! 1. The HKDF-derived signing key verifies the cookie value's signature
//! 2. If verification succeeds, the value is passed to the session store to retrieve the associated
//!    Session
//! 3. For most session stores, this involves taking a SHA256 digest of the cookie value and
//!    retrieving a serialized Session from an external datastore
//!
//! ### Expiry Handling
//!
//! Sessions include expiry information in both the cookie and the serialization format.
//! Even if an adversary tampers with a cookie's expiry, Salvo validates
//! the expiry on the contained session before using it.
//!
//! ### Error Handling
//!
//! Backend load, save and destruction failures return HTTP 503 by default.
//! A load failure stops the request before application handlers execute; save or
//! destruction failures replace the downstream response. Failed destruction does
//! not remove the session cookie and does not guarantee server-side revocation.
//! Applications can explicitly choose the legacy best-effort behavior using
//! [`HandlerBuilder::store_error_policy`]. Missing or expired sessions still
//! create a new empty session.
//!
//! ## Stale/Expired Session Cleanup
//!
//! Any session store (except the cookie store) will accumulate stale sessions over time.
//! Although Salvo ensures expired sessions won't be used, it remains the
//! application's responsibility to periodically call cleanup on the session
//! store if required.
//!
//! Read more: <https://salvo.rs>
#![doc(html_favicon_url = "https://salvo.rs/favicon-32x32.png")]
#![doc(html_logo_url = "https://salvo.rs/images/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::fmt::{self, Formatter};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose;
use cookie::{Cookie, Key, KeyError, SameSite};
use hmac::{Hmac, KeyInit, Mac};
use salvo_core::http::SecureCookiePolicy;
use salvo_core::{Depot, Error, FlowCtrl, Handler, Request, Response, async_trait};
#[cfg(feature = "encrypted-cookie")]
#[cfg_attr(docsrs, doc(cfg(feature = "encrypted-cookie")))]
pub use saysion::EncryptedCookieStore;
pub use saysion::{
    ClientSessionCodec, CookieStore, DynSessionStore, ExpiredSessionStore, MemoryStore,
    PrincipalSessionStore, Result as SessionResult, Session, SessionConflict, SessionError,
    SessionSnapshot, SessionStore, SignedCookieStore, StoreCapabilities,
};
use sha2::Sha256;

const BASE64_DIGEST_LEN: usize = 44;
const COOKIE_MAC_DOMAIN: &[u8] = b"salvo-session:cookie-v2:";
const DEFAULT_COOKIE_NAME: &str = "salvo.session.id";
const HOST_PREFIXED_COOKIE_NAME: &str = "__Host-salvo.session.id";
const MAX_SIGNATURE_CHECKS: usize = 32;
const MAX_STORE_LOADS: usize = 4;

#[derive(Clone)]
struct CookieSigning {
    hmac: Hmac<Sha256>,
    fallback_hmacs: Vec<Hmac<Sha256>>,
}

fn primed_cookie_hmac(signing_key: &[u8], cookie_name: &str) -> Result<Hmac<Sha256>, Error> {
    let mut mac = Hmac::<Sha256>::new_from_slice(signing_key)
        .map_err(|_| Error::Other("invalid key length".into()))?;
    mac.update(COOKIE_MAC_DOMAIN);
    mac.update(&(cookie_name.len() as u64).to_le_bytes());
    mac.update(cookie_name.as_bytes());
    Ok(mac)
}

/// Trait for `Depot` to get and set session.
pub trait SessionDepotExt {
    /// Sets session
    fn set_session(&mut self, session: Session) -> &mut Self;
    /// Take session
    fn take_session(&mut self) -> Option<Session>;
    /// Get session reference
    fn session(&self) -> Option<&Session>;
    /// Get session mutable reference
    fn session_mut(&mut self) -> Option<&mut Session>;
}

#[derive(Default)]
struct SessionState {
    current: Option<Session>,
    loaded_id: Option<String>,
    // Only the identity loaded from the backend can need cleanup. Intermediate
    // replacements have never been persisted by this middleware.
    replaced: Option<Session>,
}

enum SessionAction {
    Keep,
    Destroy(Session),
    Save(Session),
    Touch(Session),
}

impl SessionState {
    fn replace(&mut self, session: Session) {
        if let Some(previous) = self.current.replace(session)
            && self.loaded_id.as_deref() == Some(previous.id().as_str())
            && self
                .current
                .as_ref()
                .is_some_and(|s| s.id() != previous.id())
        {
            self.replaced = Some(previous);
        }
    }

    fn finish(self, save_unchanged: bool) -> (SessionAction, Option<Session>) {
        let Some(session) = self.current else {
            return (SessionAction::Keep, self.replaced);
        };
        let original = self.loaded_id.as_deref() == Some(session.id().as_str());
        let action = if session.is_destroyed() {
            SessionAction::Destroy(session)
        } else if session.data_changed() {
            SessionAction::Save(session)
        } else if !save_unchanged {
            SessionAction::Keep
        } else if original && self.replaced.is_none() {
            SessionAction::Touch(session)
        } else {
            SessionAction::Save(session)
        };
        (action, self.replaced.filter(|_| !original))
    }
}

impl SessionDepotExt for Depot {
    fn set_session(&mut self, session: Session) -> &mut Self {
        if let Ok(state) = self.get_typed_mut::<SessionState>() {
            state.replace(session);
        } else {
            self.insert_typed(SessionState {
                current: Some(session),
                ..Default::default()
            });
        }
        self
    }

    fn take_session(&mut self) -> Option<Session> {
        self.get_typed_mut::<SessionState>().ok()?.current.take()
    }

    fn session(&self) -> Option<&Session> {
        self.get_typed::<SessionState>().ok()?.current.as_ref()
    }

    fn session_mut(&mut self) -> Option<&mut Session> {
        self.get_typed_mut::<SessionState>().ok()?.current.as_mut()
    }
}

/// How session middleware handles backend failures.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreErrorPolicy {
    /// Return HTTP 503, stopping downstream handlers when loading fails.
    #[default]
    FailClosed,
    /// Log the error and retain the legacy best-effort behavior.
    ///
    /// Loading uses an empty session; save failures preserve the response;
    /// destruction failures still remove the client cookie. This cannot assure
    /// persistence or server-side revocation and is unsuitable for critical auth.
    Ignore,
}

/// Explicit authentication capability declaration for [`SessionStore`]s used
/// without an outer [`SessionHandler`] HMAC layer.
///
/// By default, [`Self::authenticates_cookie`] delegates to
/// [`StoreCapabilities::is_server_side`]: stateful server-side stores issue
/// opaque server-validated identifiers and return `true`, whereas stateless
/// client-side cookie codecs serialize session state directly into the browser
/// cookie and return `false` unless they override [`Self::authenticates_cookie`]
/// to attest that every cookie payload is cryptographically authenticated
/// (as [`SignedCookieStore`] and `EncryptedCookieStore` do).
///
/// For type-erased dynamic stores and external backend adapters:
/// - `Arc<dyn DynSessionStore>` accepts server-side stores (`is_server_side() == true`) and rejects
///   client-side codecs (such as a type-erased [`CookieStore`]), because [`DynSessionStore`] does
///   not carry client-codec authentication proof.
/// - [`AuthenticatedDynStore`] (wrapping `Arc<dyn AuthenticatedDynSessionStore>`) preserves
///   [`Self::authenticates_cookie`] across type erasure so dynamic [`SignedCookieStore`] /
///   `EncryptedCookieStore` instances remain usable while dynamic [`CookieStore`] instances are
///   still rejected.
/// - [`ServerSideStore`] wraps external server-side [`SessionStore`] backends (whose crates cannot
///   implement [`SessionStoreAuth`] directly due to orphan rules) while still rejecting any wrapped
///   client-side codec.
pub trait SessionStoreAuth: SessionStore {
    /// Returns `true` when cookie values accepted by this store are safe to load
    /// without an outer middleware HMAC signature.
    fn authenticates_cookie(&self) -> bool {
        self.capabilities().is_server_side()
    }
}

impl SessionStoreAuth for CookieStore {}
impl SessionStoreAuth for MemoryStore {}

impl SessionStoreAuth for SignedCookieStore {
    fn authenticates_cookie(&self) -> bool {
        true
    }
}

#[cfg(feature = "encrypted-cookie")]
#[cfg_attr(docsrs, doc(cfg(feature = "encrypted-cookie")))]
impl SessionStoreAuth for EncryptedCookieStore {
    fn authenticates_cookie(&self) -> bool {
        true
    }
}

impl SessionStoreAuth for std::sync::Arc<dyn DynSessionStore> {}

/// Zero-cost adapter that derives [`SessionStoreAuth`] from
/// [`StoreCapabilities::is_server_side`] for external server-side [`SessionStore`]
/// types (such as optional `saysion` database backends) that cannot implement
/// [`SessionStoreAuth`] directly due to Rust's orphan rules.
///
/// Wrapping a client-side store (`is_server_side() == false`, such as
/// [`CookieStore`]) still reports `authenticates_cookie() == false` and is
/// rejected by [`HandlerBuilder::without_signing`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ServerSideStore<S>(pub S);

impl<S> ServerSideStore<S> {
    /// Wraps `store` so its [`SessionStoreAuth`] capability is checked via
    /// [`StoreCapabilities::is_server_side`].
    #[inline]
    #[must_use]
    pub const fn new(store: S) -> Self {
        Self(store)
    }

    /// Unwraps the inner store.
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> S {
        self.0
    }
}

impl<S: SessionStore> SessionStore for ServerSideStore<S> {
    fn capabilities(&self) -> StoreCapabilities {
        SessionStore::capabilities(&self.0)
    }

    fn load_session(
        &self,
        cookie_value: String,
    ) -> impl std::future::Future<Output = SessionResult<Option<Session>>> + Send {
        SessionStore::load_session(&self.0, cookie_value)
    }

    fn store_session(
        &self,
        session: Session,
    ) -> impl std::future::Future<Output = SessionResult<Option<String>>> + Send {
        SessionStore::store_session(&self.0, session)
    }

    fn touch_session(
        &self,
        session: Session,
    ) -> impl std::future::Future<Output = SessionResult<Option<String>>> + Send {
        SessionStore::touch_session(&self.0, session)
    }

    fn destroy_session(
        &self,
        session: Session,
    ) -> impl std::future::Future<Output = SessionResult> + Send {
        SessionStore::destroy_session(&self.0, session)
    }

    fn clear_store(&self) -> impl std::future::Future<Output = SessionResult> + Send {
        SessionStore::clear_store(&self.0)
    }
}

impl<S: SessionStore> SessionStoreAuth for ServerSideStore<S> {}

/// Object-safe dynamic-dispatch adapter for [`SessionStore`]s that implement
/// [`SessionStoreAuth`], preserving their [`SessionStoreAuth::authenticates_cookie`]
/// capability declaration across type erasure.
pub trait AuthenticatedDynSessionStore: DynSessionStore {
    /// Returns `true` when cookie values accepted by this store are safe to load
    /// without an outer middleware HMAC signature.
    fn authenticates_cookie(&self) -> bool;
}

impl<T: SessionStoreAuth + Send + Sync> AuthenticatedDynSessionStore for T {
    fn authenticates_cookie(&self) -> bool {
        SessionStoreAuth::authenticates_cookie(self)
    }
}

/// Type-erased dynamic [`SessionStore`] adapter that preserves explicit
/// [`SessionStoreAuth::authenticates_cookie`] declarations across dynamic dispatch.
///
/// Unlike `Arc<dyn DynSessionStore>`, which only knows [`StoreCapabilities`] and
/// therefore rejects all client-side codecs under [`HandlerBuilder::without_signing`],
/// `AuthenticatedDynStore` retains [`SessionStoreAuth::authenticates_cookie`] so
/// dynamic [`SignedCookieStore`] and `EncryptedCookieStore` instances remain
/// usable while dynamic [`CookieStore`] instances are still rejected.
#[derive(Clone)]
pub struct AuthenticatedDynStore(std::sync::Arc<dyn AuthenticatedDynSessionStore>);

impl fmt::Debug for AuthenticatedDynStore {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthenticatedDynStore")
            .field("capabilities", &self.0.capabilities())
            .field("authenticates_cookie", &self.0.authenticates_cookie())
            .finish()
    }
}

impl AuthenticatedDynStore {
    /// Wraps a concrete [`SessionStoreAuth`] in a type-erased [`AuthenticatedDynStore`].
    #[inline]
    #[must_use]
    pub fn new<S>(store: S) -> Self
    where
        S: SessionStoreAuth + Send + Sync + 'static,
    {
        Self(std::sync::Arc::new(store))
    }

    /// Wraps an existing `Arc<dyn AuthenticatedDynSessionStore>`.
    #[inline]
    #[must_use]
    pub fn from_arc(store: std::sync::Arc<dyn AuthenticatedDynSessionStore>) -> Self {
        Self(store)
    }

    /// Returns a reference to the underlying trait object.
    #[inline]
    #[must_use]
    pub fn as_dyn(&self) -> &dyn AuthenticatedDynSessionStore {
        &*self.0
    }
}

impl From<std::sync::Arc<dyn AuthenticatedDynSessionStore>> for AuthenticatedDynStore {
    #[inline]
    fn from(store: std::sync::Arc<dyn AuthenticatedDynSessionStore>) -> Self {
        Self(store)
    }
}

impl SessionStore for AuthenticatedDynStore {
    fn capabilities(&self) -> StoreCapabilities {
        self.0.capabilities()
    }

    async fn load_session(&self, cookie_value: String) -> SessionResult<Option<Session>> {
        self.0.load_session(cookie_value).await
    }

    async fn store_session(&self, session: Session) -> SessionResult<Option<String>> {
        self.0.store_session(session).await
    }

    async fn touch_session(&self, session: Session) -> SessionResult<Option<String>> {
        self.0.touch_session(session).await
    }

    async fn destroy_session(&self, session: Session) -> SessionResult {
        self.0.destroy_session(session).await
    }

    async fn clear_store(&self) -> SessionResult {
        self.0.clear_store().await
    }
}

impl SessionStoreAuth for AuthenticatedDynStore {
    fn authenticates_cookie(&self) -> bool {
        self.0.authenticates_cookie()
    }
}

/// Type alias for [`HandlerBuilder`].
pub type SessionHandlerBuilder<S> = HandlerBuilder<S>;

/// `HandlerBuilder` is a builder for [`SessionHandler`].
pub struct HandlerBuilder<S> {
    store: S,
    cookie_path: String,
    cookie_name: String,
    cookie_domain: Option<String>,
    session_ttl: Option<Duration>,
    save_unchanged: bool,
    store_error_policy: StoreErrorPolicy,
    same_site_policy: SameSite,
    secure_cookie_policy: SecureCookiePolicy,
    key: Option<Key>,
    fallback_keys: Vec<Key>,
    cookie_context_binder: Option<fn(S, &str) -> S>,
    store_auth_checker: Option<fn(&S) -> bool>,
}
impl<S> fmt::Debug for HandlerBuilder<S>
where
    S: SessionStore + fmt::Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandlerBuilder")
            .field("store", &self.store)
            .field("cookie_path", &self.cookie_path)
            .field("cookie_name", &self.cookie_name)
            .field("cookie_domain", &self.cookie_domain)
            .field("session_ttl", &self.session_ttl)
            .field("same_site_policy", &self.same_site_policy)
            .field("secure_cookie_policy", &self.secure_cookie_policy)
            .field("key", &"..")
            .field("fallback_keys", &"..")
            .field("save_unchanged", &self.save_unchanged)
            .field("store_error_policy", &self.store_error_policy)
            .finish()
    }
}

impl<S> HandlerBuilder<S>
where
    S: SessionStore,
{
    /// Creates a new `HandlerBuilder`.
    ///
    /// # Security Note
    ///
    /// The `secret` must be at least 64 bytes (512 bits) for adequate security. Will panic on keys
    /// shorter than 64 bytes. For non-panicking version, use [`HandlerBuilder::try_new`].
    ///
    /// **Example of generating a secure key:**
    /// ```ignore
    /// use rand::RngCore;
    /// let mut key = [0u8; 64];
    /// rand::rngs::OsRng.fill_bytes(&mut key);
    /// ```
    #[inline]
    #[must_use]
    pub fn new(store: S, secret: &[u8]) -> Self {
        Self::try_new(store, secret).expect("secret key must be at least 64 bytes")
    }

    /// Try creating new `HandlerBuilder`
    ///
    /// # Security Note
    ///
    /// The `secret` must be at least 64 bytes (512 bits) for adequate security.
    ///
    /// **Example of generating a secure key:**
    /// ```ignore
    /// use rand::RngCore;
    /// let mut key = [0u8; 64];
    /// rand::rngs::OsRng.fill_bytes(&mut key);
    /// ```
    #[inline]
    pub fn try_new(store: S, secret: &[u8]) -> Result<Self, KeyError> {
        let key = Key::try_from(secret)?;
        Ok(Self {
            store,
            save_unchanged: true,
            store_error_policy: StoreErrorPolicy::default(),
            cookie_path: "/".into(),
            cookie_name: DEFAULT_COOKIE_NAME.into(),
            cookie_domain: None,
            same_site_policy: SameSite::Lax,
            secure_cookie_policy: SecureCookiePolicy::AutoFromScheme,
            session_ttl: Some(Duration::from_secs(24 * 60 * 60)),
            key: Some(key),
            fallback_keys: vec![],
            cookie_context_binder: None,
            store_auth_checker: None,
        })
    }

    /// Creates a `HandlerBuilder` without an outer middleware HMAC layer.
    ///
    /// Use this when `store` already authenticates (and optionally encrypts)
    /// its own cookie payload — such as [`SignedCookieStore`] or
    /// `EncryptedCookieStore` — or uses high-entropy server-side
    /// session tokens, avoiding redundant double-HMAC signing and Base64
    /// size overhead.
    ///
    /// # Security Warning
    ///
    /// `store` must declare cookie authentication capability via
    /// [`SessionStoreAuth`]. Unauthenticated client-side codecs such as
    /// [`CookieStore`] (including when type-erased behind
    /// [`Arc<dyn DynSessionStore>`](DynSessionStore), [`AuthenticatedDynStore`],
    /// or [`ServerSideStore`]) are rejected by [`Self::build`].
    #[inline]
    #[must_use]
    pub fn without_signing(store: S) -> Self
    where
        S: SessionStoreAuth,
    {
        Self {
            store,
            save_unchanged: true,
            store_error_policy: StoreErrorPolicy::default(),
            cookie_path: "/".into(),
            cookie_name: DEFAULT_COOKIE_NAME.into(),
            cookie_domain: None,
            same_site_policy: SameSite::Lax,
            secure_cookie_policy: SecureCookiePolicy::AutoFromScheme,
            session_ttl: Some(Duration::from_secs(24 * 60 * 60)),
            key: None,
            fallback_keys: vec![],
            cookie_context_binder: None,
            store_auth_checker: Some(S::authenticates_cookie),
        }
    }

    /// Sets backend failure handling. Defaults to [`StoreErrorPolicy::FailClosed`].
    ///
    /// Fail-closed save and destroy errors replace the response with HTTP 503;
    /// application side effects already performed cannot be rolled back.
    #[must_use]
    pub fn store_error_policy(mut self, policy: StoreErrorPolicy) -> Self {
        self.store_error_policy = policy;
        self
    }

    /// Sets a cookie path for this session middleware.
    ///
    /// The default for this value is "/".
    #[inline]
    #[must_use]
    pub fn cookie_path(mut self, cookie_path: impl Into<String>) -> Self {
        self.cookie_path = cookie_path.into();
        self
    }

    /// Sets a session ttl. This will be used both for the cookie
    /// expiry and also for the session-internal expiry.
    ///
    /// The default for this value is one day. Set this to None to not
    /// set a cookie or session expiry. This is not recommended.
    #[inline]
    #[must_use]
    pub fn session_ttl(mut self, session_ttl: Option<Duration>) -> Self {
        self.session_ttl = session_ttl;
        self
    }

    /// Sets the name of the cookie that the session is stored with or in.
    ///
    /// If you are running multiple Salvo applications on the same
    /// domain, you will need different values for each
    /// application. The default value is `"salvo.session.id"`.
    #[inline]
    #[must_use]
    /// Names starting with `__Secure-` or `__Host-` always require Secure.
    /// For `__Host-`, building fails unless the path is `/` and no domain is set.
    pub fn cookie_name(mut self, cookie_name: impl Into<String>) -> Self {
        self.cookie_name = cookie_name.into();
        self
    }

    /// Sets the `save_unchanged` value.
    ///
    /// When `save_unchanged` is enabled, a session cookie will always be set.
    ///
    /// When disabled, a new session is saved only after the application changes
    /// its data or metadata. Existing sessions still renew their configured TTL.
    /// With no TTL, an unchanged existing session skips storage as well.
    #[inline]
    #[must_use]
    pub fn save_unchanged(mut self, value: bool) -> Self {
        self.save_unchanged = value;
        self
    }

    /// Sets the same site policy for the session cookie. Defaults to
    /// SameSite::Lax. See [incrementally better
    /// cookies](https://tools.ietf.org/html/draft-west-cookie-incrementalism-01)
    /// for more information about this setting.
    #[inline]
    #[must_use]
    pub fn same_site_policy(mut self, policy: SameSite) -> Self {
        self.same_site_policy = policy;
        self
    }

    /// Forces the `Secure` attribute for session cookies.
    ///
    /// By default this is detected from the request URI scheme. Use this option in
    /// production when TLS is terminated before the Salvo application.
    #[inline]
    #[must_use]
    pub fn secure_cookie(mut self, secure: bool) -> Self {
        self.secure_cookie_policy = SecureCookiePolicy::from_bool(secure);
        self
    }

    /// Sets the policy used to decide whether session cookies include `Secure`.
    ///
    /// The default policy is [`SecureCookiePolicy::AutoFromScheme`]. `SameSite::None`
    /// session cookies are always sent with `Secure`.
    #[inline]
    #[must_use]
    pub fn secure_cookie_policy(mut self, policy: SecureCookiePolicy) -> Self {
        self.secure_cookie_policy = policy;
        self
    }

    /// Sets the domain of the cookie.
    #[inline]
    #[must_use]
    pub fn cookie_domain(mut self, cookie_domain: impl AsRef<str>) -> Self {
        self.cookie_domain = Some(cookie_domain.as_ref().to_owned());
        self
    }
    /// Sets fallbacks.
    #[inline]
    #[must_use]
    pub fn fallback_keys(mut self, keys: Vec<impl Into<Key>>) -> Self {
        self.fallback_keys = keys.into_iter().map(|s| s.into()).collect();
        self
    }

    /// Add fallback secret.
    #[inline]
    #[must_use]
    pub fn add_fallback_key(mut self, key: impl Into<Key>) -> Self {
        self.fallback_keys.push(key.into());
        self
    }

    /// Configures the session cookie with the RFC 6265bis `__Host-` prefix
    /// (`"__Host-salvo.session.id"`), `Path=/`, no `Domain` attribute, and
    /// [`SecureCookiePolicy::Always`] so sibling subdomains and plaintext HTTP
    /// origins cannot plant or overwrite the session cookie.
    #[inline]
    #[must_use]
    pub fn host_prefixed(mut self) -> Self {
        self.cookie_name = HOST_PREFIXED_COOKIE_NAME.into();
        self.cookie_path = "/".into();
        self.cookie_domain = None;
        self.secure_cookie_policy = SecureCookiePolicy::Always;
        self
    }

    /// Build `SessionHandler`
    pub fn build(self) -> Result<SessionHandler<S>, Error> {
        if self.key.is_none()
            && !self
                .store_auth_checker
                .is_some_and(|check| check(&self.store))
        {
            return Err(Error::Other(
                "session store does not declare cookie authentication capability and cannot be used with without_signing; provide a signing secret or use SignedCookieStore / EncryptedCookieStore".into(),
            ));
        }
        if self.cookie_name.starts_with("__Host-")
            && (self.cookie_path != "/" || self.cookie_domain.is_some())
        {
            return Err(Error::Other(
                "__Host- cookies require Path=/ and no Domain".into(),
            ));
        }
        let Self {
            store,
            save_unchanged,
            store_error_policy,
            cookie_path,
            cookie_name,
            cookie_domain,
            session_ttl,
            same_site_policy,
            secure_cookie_policy,
            key,
            fallback_keys,
            cookie_context_binder,
            store_auth_checker: _,
        } = self;
        let store = match cookie_context_binder {
            Some(bind) => bind(store, &cookie_name),
            None => store,
        };
        let secure_cookie_policy =
            if cookie_name.starts_with("__Host-") || cookie_name.starts_with("__Secure-") {
                SecureCookiePolicy::Always
            } else {
                secure_cookie_policy
            };
        let signing = match key {
            Some(key) => {
                let hmac = primed_cookie_hmac(key.signing(), &cookie_name)?;
                let fallback_hmacs = fallback_keys
                    .iter()
                    .map(|key| primed_cookie_hmac(key.signing(), &cookie_name))
                    .collect::<Result<Vec<_>, _>>()?;
                Some(CookieSigning {
                    hmac,
                    fallback_hmacs,
                })
            }
            None => None,
        };
        Ok(SessionHandler {
            store,
            save_unchanged,
            store_error_policy,
            cookie_path,
            cookie_name,
            cookie_domain,
            session_ttl,
            same_site_policy,
            secure_cookie_policy,
            signing,
        })
    }

    /// Fallibly builds [`SessionHandler`].
    ///
    /// This is an alias for [`Self::build`].
    #[inline]
    pub fn try_build(self) -> Result<SessionHandler<S>, Error> {
        self.build()
    }
}

impl HandlerBuilder<SignedCookieStore> {
    /// Creates a [`HandlerBuilder`] backed by a self-authenticated [`SignedCookieStore`]
    /// without redundant outer middleware HMAC signing, binding the store's authentication
    /// context to the configured HTTP cookie name (`"salvo.session.id"` by default, and
    /// automatically updated if [`Self::cookie_name`] is called before [`Self::build`]).
    ///
    /// The `key` must contain at least 32 bytes of cryptographically random secret material.
    #[inline]
    pub fn signed_cookie(key: impl AsRef<[u8]>) -> SessionResult<Self> {
        Self::signed_cookie_with_name(DEFAULT_COOKIE_NAME, key)
    }

    /// Creates a [`HandlerBuilder`] backed by a self-authenticated [`SignedCookieStore`]
    /// with `cookie_name` set on both the HTTP cookie and [`SignedCookieStore::with_context`],
    /// without redundant outer middleware HMAC signing.
    ///
    /// If [`Self::cookie_name`] is subsequently changed before [`Self::build`], the
    /// [`SignedCookieStore`] domain-separation context is automatically updated to match.
    ///
    /// The `key` must contain at least 32 bytes of cryptographically random secret material.
    #[inline]
    pub fn signed_cookie_with_name(
        cookie_name: impl Into<String>,
        key: impl AsRef<[u8]>,
    ) -> SessionResult<Self> {
        let cookie_name = cookie_name.into();
        let store = SignedCookieStore::new(key)?.with_context(&cookie_name);
        let mut builder = Self::without_signing(store).cookie_name(cookie_name);
        builder.cookie_context_binder = Some(|store, name| store.with_context(name));
        Ok(builder)
    }
}

#[cfg(feature = "encrypted-cookie")]
#[cfg_attr(docsrs, doc(cfg(feature = "encrypted-cookie")))]
impl HandlerBuilder<EncryptedCookieStore> {
    /// Creates a [`HandlerBuilder`] backed by an AEAD-encrypted [`EncryptedCookieStore`]
    /// without redundant outer middleware HMAC signing, binding the store's AEAD AAD
    /// context to the configured HTTP cookie name (`"salvo.session.id"` by default, and
    /// automatically updated if [`Self::cookie_name`] is called before [`Self::build`]).
    ///
    /// The `key` must contain at least 32 bytes of cryptographically random secret material.
    #[inline]
    pub fn encrypted_cookie(key: impl AsRef<[u8]>) -> SessionResult<Self> {
        Self::encrypted_cookie_with_name(DEFAULT_COOKIE_NAME, key)
    }

    /// Creates a [`HandlerBuilder`] backed by an AEAD-encrypted [`EncryptedCookieStore`]
    /// with `cookie_name` set on both the HTTP cookie and [`EncryptedCookieStore::with_context`],
    /// without redundant outer middleware HMAC signing.
    ///
    /// If [`Self::cookie_name`] is subsequently changed before [`Self::build`], the
    /// [`EncryptedCookieStore`] AEAD AAD context is automatically updated to match.
    ///
    /// The `key` must contain at least 32 bytes of cryptographically random secret material.
    #[inline]
    pub fn encrypted_cookie_with_name(
        cookie_name: impl Into<String>,
        key: impl AsRef<[u8]>,
    ) -> SessionResult<Self> {
        let cookie_name = cookie_name.into();
        let store = EncryptedCookieStore::new(key)?.with_context(&cookie_name);
        let mut builder = Self::without_signing(store).cookie_name(cookie_name);
        builder.cookie_context_binder = Some(|store, name| store.with_context(name));
        Ok(builder)
    }
}

/// `SessionHandler` is a middleware for session.
pub struct SessionHandler<S> {
    store: S,
    cookie_path: String,
    cookie_name: String,
    cookie_domain: Option<String>,
    session_ttl: Option<Duration>,
    save_unchanged: bool,
    store_error_policy: StoreErrorPolicy,
    same_site_policy: SameSite,
    secure_cookie_policy: SecureCookiePolicy,
    signing: Option<CookieSigning>,
}
impl<S> fmt::Debug for SessionHandler<S>
where
    S: SessionStore + fmt::Debug,
{
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandler")
            .field("store", &self.store)
            .field("cookie_path", &self.cookie_path)
            .field("cookie_name", &self.cookie_name)
            .field("cookie_domain", &self.cookie_domain)
            .field("session_ttl", &self.session_ttl)
            .field("same_site_policy", &self.same_site_policy)
            .field("secure_cookie_policy", &self.secure_cookie_policy)
            .field("key", &"..")
            .field("fallback_keys", &"..")
            .field("save_unchanged", &self.save_unchanged)
            .field("store_error_policy", &self.store_error_policy)
            .finish()
    }
}
#[async_trait]
impl<S> Handler for SessionHandler<S>
where
    S: SessionStore + Send + Sync + 'static,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        let loaded = match self.load_from_request(req).await {
            Ok(session) => session,
            Err(error) => {
                tracing::error!(error = ?error, "load session error");
                if self.store_error_policy == StoreErrorPolicy::FailClosed {
                    Self::store_unavailable(res, ctrl);
                    return;
                }
                None
            }
        };
        let loaded_id = loaded.as_ref().map(Session::id);
        let is_new = loaded.is_none();
        let mut session = loaded.unwrap_or_default();
        let mut ttl_renewed_existing = false;
        if let Some(ttl) = self.session_ttl {
            session.expire_in(ttl);
            ttl_renewed_existing = !is_new;
            // Reset change tracking after applying the middleware's baseline TTL so
            // `session.data_changed()` tracks downstream handler mutations only.
            session.reset_data_changed();
        }

        depot.insert_typed(SessionState {
            current: Some(session),
            loaded_id,
            replaced: None,
        });

        ctrl.call_next(req, depot, res).await;
        if ctrl.is_ceased() {
            return;
        }

        let Ok(state) = depot.remove_typed::<SessionState>() else {
            return;
        };
        let (action, replaced) = state.finish(self.save_unchanged || ttl_renewed_existing);
        let secure =
            || self.same_site_policy == SameSite::None || self.secure_cookie_policy.is_secure(req);
        let destroy = matches!(action, SessionAction::Destroy(_));
        let passive = matches!(action, SessionAction::Touch(_));
        let result = match action {
            SessionAction::Keep => Ok(None),
            SessionAction::Destroy(_) if !self.store.capabilities().server_side_revocation => {
                Ok(None)
            }
            SessionAction::Destroy(session) => {
                self.store.destroy_session(session).await.map(|_| None)
            }
            SessionAction::Save(session) => self.store.store_session(session).await,
            SessionAction::Touch(session) => self.store.touch_session(session).await,
        };
        let cookie_value = match result {
            Ok(value) => value,
            Err(e) if passive && e.is_conflict() => {
                tracing::debug!(error = ?e, "skipping passive renewal of concurrently removed or rotated session");
                return;
            }
            Err(e) => {
                tracing::error!(error = ?e, "session persistence failed");
                if self.store_error_policy == StoreErrorPolicy::FailClosed {
                    Self::store_unavailable(res, ctrl);
                    return;
                }
                if !destroy {
                    return;
                }
                None
            }
        };
        // Never invalidate the previous identity before a replacement is saved.
        if let Some(previous) = replaced
            && self.store.capabilities().server_side_revocation
            && let Err(e) = self.store.destroy_session(previous).await
        {
            tracing::error!(error = ?e, "unable to destroy replaced session");
            if self.store_error_policy == StoreErrorPolicy::FailClosed {
                Self::store_unavailable(res, ctrl);
                return;
            }
        }
        if destroy {
            res.remove_cookie_with(self.build_removal_cookie(secure()));
        } else if let Some(value) = cookie_value {
            res.add_cookie(self.build_cookie(secure(), value));
        }
    }
}

impl<S> SessionHandler<S>
where
    S: SessionStore + Send + Sync + 'static,
{
    /// Creates a new `HandlerBuilder`.
    #[must_use]
    pub fn builder(store: S, secret: &[u8]) -> HandlerBuilder<S> {
        HandlerBuilder::new(store, secret)
    }

    /// Fallibly creates a new [`HandlerBuilder`], returning [`KeyError`] when `secret` is
    /// shorter than 64 bytes instead of panicking.
    #[inline]
    pub fn try_builder(store: S, secret: &[u8]) -> Result<HandlerBuilder<S>, KeyError> {
        HandlerBuilder::try_new(store, secret)
    }

    /// Creates a `HandlerBuilder` without an outer middleware HMAC signature.
    ///
    /// See [`HandlerBuilder::without_signing`] for security requirements.
    #[must_use]
    pub fn without_signing(store: S) -> HandlerBuilder<S>
    where
        S: SessionStoreAuth,
    {
        HandlerBuilder::without_signing(store)
    }
    #[inline]
    async fn load(&self, cookie_value: Option<String>) -> saysion::Result<Option<Session>> {
        let session = match cookie_value {
            Some(cookie_value) => match self.store.load_session(cookie_value).await {
                Ok(session) => session,
                Err(error) if error.is_invalid_token() || error.is_conflict() => {
                    tracing::debug!(
                        error = ?error,
                        "ignoring unrecognized or conflicted session cookie value"
                    );
                    None
                }
                Err(error) => return Err(error),
            },
            None => None,
        };

        Ok(session.and_then(Session::validate))
    }

    async fn load_from_request(&self, req: &Request) -> saysion::Result<Option<Session>> {
        let has_delta = req
            .cookies()
            .delta()
            .any(|cookie| cookie.name() == self.cookie_name);
        if has_delta || !req.headers().contains_key(salvo_core::http::header::COOKIE) {
            let cookie_value = req
                .cookies()
                .get(&self.cookie_name)
                .and_then(|cookie| self.verify_signature(cookie.value()).ok());
            return self.load(cookie_value).await;
        }

        let mut candidates = Vec::new();
        let mut first_header_value: Option<String> = None;
        for header in req.headers().get_all(salvo_core::http::header::COOKIE) {
            let Ok(header) = header.to_str() else {
                continue;
            };
            for pair in header.split(';').map(str::trim) {
                let Ok(cookie) = Cookie::parse(pair) else {
                    continue;
                };
                // Keep cookie names as exact wire identifiers so percent-encoded names
                // cannot alias `__Host-` or `__Secure-` session cookies.
                if cookie.name() != self.cookie_name {
                    continue;
                }
                let Some(decoded_value) = decode_cookie_value(cookie.value()) else {
                    continue;
                };
                if candidates.len() < MAX_SIGNATURE_CHECKS {
                    candidates.push(decoded_value.clone());
                }
                if first_header_value.is_none() {
                    first_header_value = Some(decoded_value);
                }
            }
        }

        // Respect upstream middleware edits to `req.cookies_mut()` (such as clearing
        // the jar or replacing the original cookie) whenever Salvo's deterministic
        // First-Wins `CookieJar` diverges from the first wire `Cookie` value.
        // Otherwise verify bounded wire candidates in order so forged duplicates
        // cannot shadow a valid signed session cookie (RFC 6265 §4.2.2 / §5.4).
        let jar_value = req.cookies().get(&self.cookie_name).map(Cookie::value);
        if jar_value != first_header_value.as_deref() {
            let cookie_value = jar_value.and_then(|val| self.verify_signature(val).ok());
            return self.load(cookie_value).await;
        }

        let mut store_loads = 0usize;
        for candidate in candidates {
            if let Ok(verified) = self.verify_signature(&candidate) {
                store_loads += 1;
                if let Some(session) = self.load(Some(verified)).await? {
                    return Ok(Some(session));
                }
                if store_loads >= MAX_STORE_LOADS {
                    break;
                }
            }
        }
        Ok(None)
    }

    fn store_unavailable(res: &mut Response, ctrl: &mut FlowCtrl) {
        // The old representation and redirect headers no longer describe this error.
        for name in [
            "content-length",
            "content-encoding",
            "content-range",
            "etag",
            "last-modified",
            "location",
        ] {
            res.headers_mut().remove(name);
        }
        res.render(salvo_core::http::StatusError::service_unavailable());
        ctrl.skip_rest();
    }
    /// Verifies the cookie value's domain-separated, cookie-name-bound HMAC
    /// signature (or passes through directly when outer signing is disabled).
    fn verify_signature(&self, cookie_value: &str) -> Result<String, Error> {
        let Some(signing) = &self.signing else {
            return Ok(cookie_value.to_owned());
        };
        // Split [MAC | original-value] into its two parts.
        //
        // The digest prefix is always ASCII base64; if the cookie value's
        // 44th byte falls inside a multi-byte UTF-8 codepoint, the value is
        // malformed and we reject it instead of panicking via `split_at`.
        let Some((digest_str, value)) = cookie_value.split_at_checked(BASE64_DIGEST_LEN) else {
            return Err(Error::Other(
                "length of value is <= BASE64_DIGEST_LEN".into(),
            ));
        };
        let digest = general_purpose::STANDARD
            .decode(digest_str)
            .map_err(|_| Error::Other("bad base64 digest".into()))?;

        // Perform verification against the pre-primed cookie-name-bound HMAC.
        let mut hmac = signing.hmac.clone();
        hmac.update(value.as_bytes());
        if hmac.verify_slice(&digest).is_ok() {
            return Ok(value.to_owned());
        }
        for fallback in &signing.fallback_hmacs {
            let mut hmac = fallback.clone();
            hmac.update(value.as_bytes());
            if hmac.verify_slice(&digest).is_ok() {
                return Ok(value.to_owned());
            }
        }
        Err(Error::Other("value did not verify".into()))
    }
    fn build_cookie(&self, secure: bool, cookie_value: String) -> Cookie<'static> {
        let mut cookie = Cookie::build((self.cookie_name.clone(), cookie_value))
            .http_only(true)
            .same_site(self.same_site_policy)
            .secure(secure)
            .path(self.cookie_path.clone())
            .build();

        if let Some(ttl) = self.session_ttl {
            cookie.set_expires(Some((std::time::SystemTime::now() + ttl).into()));
        }

        if let Some(cookie_domain) = self.cookie_domain.clone() {
            cookie.set_domain(cookie_domain);
        }

        self.sign_cookie(&mut cookie);

        cookie
    }
    fn build_removal_cookie(&self, secure: bool) -> Cookie<'static> {
        let mut cookie = Cookie::build((self.cookie_name.clone(), ""))
            .http_only(true)
            .same_site(self.same_site_policy)
            .secure(secure)
            .path(self.cookie_path.clone())
            .build();

        if let Some(cookie_domain) = self.cookie_domain.clone() {
            cookie.set_domain(cookie_domain);
        }

        cookie
    }
    /// Signs the cookie's value with the cookie-name-bound HMAC when outer
    /// signing is enabled.
    fn sign_cookie(&self, cookie: &mut Cookie<'_>) {
        let Some(signing) = &self.signing else {
            return;
        };
        let mut mac = signing.hmac.clone();
        mac.update(cookie.value().as_bytes());

        // Cookie's new value is [MAC | original-value].
        let mut new_value = general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        new_value.push_str(cookie.value());
        cookie.set_value(new_value);
    }
}

impl SessionHandler<SignedCookieStore> {
    /// Creates a [`HandlerBuilder`] backed by a context-bound [`SignedCookieStore`]
    /// without redundant outer middleware HMAC signing.
    ///
    /// See [`HandlerBuilder::signed_cookie`] for details.
    #[inline]
    pub fn signed_cookie(
        key: impl AsRef<[u8]>,
    ) -> SessionResult<HandlerBuilder<SignedCookieStore>> {
        HandlerBuilder::signed_cookie(key)
    }

    /// Creates a [`HandlerBuilder`] backed by a context-bound [`SignedCookieStore`]
    /// with `cookie_name` configured on both the HTTP cookie and the store's domain-separation
    /// context.
    ///
    /// See [`HandlerBuilder::signed_cookie_with_name`] for details.
    #[inline]
    pub fn signed_cookie_with_name(
        cookie_name: impl Into<String>,
        key: impl AsRef<[u8]>,
    ) -> SessionResult<HandlerBuilder<SignedCookieStore>> {
        HandlerBuilder::signed_cookie_with_name(cookie_name, key)
    }
}

#[cfg(feature = "encrypted-cookie")]
#[cfg_attr(docsrs, doc(cfg(feature = "encrypted-cookie")))]
impl SessionHandler<EncryptedCookieStore> {
    /// Creates a [`HandlerBuilder`] backed by a context-bound [`EncryptedCookieStore`]
    /// without redundant outer middleware HMAC signing.
    ///
    /// See [`HandlerBuilder::encrypted_cookie`] for details.
    #[inline]
    pub fn encrypted_cookie(
        key: impl AsRef<[u8]>,
    ) -> SessionResult<HandlerBuilder<EncryptedCookieStore>> {
        HandlerBuilder::encrypted_cookie(key)
    }

    /// Creates a [`HandlerBuilder`] backed by a context-bound [`EncryptedCookieStore`]
    /// with `cookie_name` configured on both the HTTP cookie and the store's AEAD AAD
    /// context.
    ///
    /// See [`HandlerBuilder::encrypted_cookie_with_name`] for details.
    #[inline]
    pub fn encrypted_cookie_with_name(
        cookie_name: impl Into<String>,
        key: impl AsRef<[u8]>,
    ) -> SessionResult<HandlerBuilder<EncryptedCookieStore>> {
        HandlerBuilder::encrypted_cookie_with_name(cookie_name, key)
    }
}

fn decode_cookie_value(value: &str) -> Option<String> {
    if !value.contains('%') {
        return Some(value.to_owned());
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use salvo_core::http::Method;
    use salvo_core::http::header::*;
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};

    use super::{
        BASE64_DIGEST_LEN, Cookie, CookieStore, HandlerBuilder, Key, MemoryStore, SameSite,
        SecureCookiePolicy, Session, SessionAction, SessionDepotExt, SessionHandler, SessionState,
        SessionStore, StoreErrorPolicy,
    };

    #[derive(Debug, Clone)]
    struct FailingStore {
        inner: MemoryStore,
        operation: &'static str,
    }

    impl SessionStore for FailingStore {
        fn capabilities(&self) -> saysion::StoreCapabilities {
            self.inner.capabilities()
        }

        async fn load_session(&self, value: String) -> saysion::Result<Option<Session>> {
            if self.operation == "load" {
                return Err(saysion::SessionError::backend(std::io::Error::other(
                    "injected load failure",
                )));
            }
            self.inner.load_session(value).await
        }
        async fn store_session(&self, session: Session) -> saysion::Result<Option<String>> {
            if self.operation == "save" {
                return Err(saysion::SessionError::backend(std::io::Error::other(
                    "injected save failure",
                )));
            }
            self.inner.store_session(session).await
        }
        async fn destroy_session(&self, session: Session) -> saysion::Result {
            if self.operation == "destroy" {
                return Err(saysion::SessionError::backend(std::io::Error::other(
                    "injected destroy failure",
                )));
            }
            self.inner.destroy_session(session).await
        }
        async fn clear_store(&self) -> saysion::Result {
            self.inner.clear_store().await
        }
    }

    #[tokio::test]
    async fn backend_failures_obey_policy() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for operation in ["load", "save", "destroy"] {
            for policy in [StoreErrorPolicy::FailClosed, StoreErrorPolicy::Ignore] {
                let inner = MemoryStore::new();
                let mut original = Session::new();
                original.insert("value", "original").unwrap();
                let value = inner.store_session(original).await.unwrap().unwrap();
                let handler = SessionHandler::builder(
                    FailingStore {
                        inner: inner.clone(),
                        operation,
                    },
                    b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
                )
                .store_error_policy(policy)
                .build()
                .unwrap();
                let cookie = handler.build_cookie(false, value.clone());
                let called = Arc::new(AtomicUsize::new(0));
                struct Application {
                    called: Arc<AtomicUsize>,
                    destroy: bool,
                }
                #[async_trait]
                impl Handler for Application {
                    async fn handle(
                        &self,
                        _req: &mut Request,
                        depot: &mut Depot,
                        res: &mut Response,
                        _ctrl: &mut FlowCtrl,
                    ) {
                        self.called.fetch_add(1, Ordering::SeqCst);
                        let session = depot.session_mut().unwrap();
                        if self.destroy {
                            session.destroy();
                        } else {
                            session.insert("value", "changed").unwrap();
                        }
                        res.headers_mut()
                            .insert(CONTENT_ENCODING, "gzip".parse().unwrap());
                        res.headers_mut()
                            .insert(CONTENT_LENGTH, "1".parse().unwrap());
                        res.render("application success");
                    }
                }
                let service = Service::new(Router::new().hoop(handler).get(Application {
                    called: called.clone(),
                    destroy: operation == "destroy",
                }));
                let response = TestClient::get("http://localhost/")
                    .add_header(
                        COOKIE,
                        format!("{}={}", cookie.name(), cookie.value()),
                        true,
                    )
                    .send(&service)
                    .await;
                let closed = policy == StoreErrorPolicy::FailClosed;
                assert_eq!(
                    response.status_code,
                    Some(if closed {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::OK
                    }),
                    "{operation}: {policy:?}"
                );
                assert_eq!(
                    called.load(Ordering::SeqCst),
                    usize::from(!(closed && operation == "load"))
                );
                if closed {
                    assert!(!response.headers().contains_key(CONTENT_ENCODING));
                    assert!(!response.headers().contains_key(SET_COOKIE));
                }
                if operation == "destroy" {
                    // The failed backend operation leaves the old credential valid;
                    // only the explicit Ignore policy pretends logout succeeded.
                    assert!(inner.load_session(value.clone()).await.unwrap().is_some());
                    assert_eq!(response.headers().contains_key(SET_COOKIE), !closed);
                }
                if operation == "save" {
                    let saved = inner.load_session(value).await.unwrap().unwrap();
                    assert_eq!(saved.get::<String>("value").unwrap(), "original");
                }
            }
        }
    }

    #[test]
    fn test_session_data() {
        let builder = SessionHandler::builder(
            saysion::CookieStore,
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .cookie_domain("test.domain")
        .cookie_name("test_cookie")
        .cookie_path("/abc")
        .same_site_policy(SameSite::Strict)
        .session_ttl(Some(Duration::from_secs(30)));
        assert!(format!("{builder:?}").contains("test_cookie"));

        let handler = builder.build().unwrap();
        assert!(format!("{handler:?}").contains("test_cookie"));
        assert_eq!(handler.cookie_domain, Some("test.domain".into()));
        assert_eq!(handler.cookie_name, "test_cookie");
        assert_eq!(handler.cookie_path, "/abc");
        assert_eq!(handler.same_site_policy, SameSite::Strict);
        assert_eq!(handler.session_ttl, Some(Duration::from_secs(30)));
    }

    #[tokio::test]
    async fn test_session_login() {
        #[handler]
        pub async fn login(req: &mut Request, depot: &mut Depot, res: &mut Response) {
            if req.method() == Method::POST {
                let mut session = Session::new();
                session
                    .insert("username", req.form::<String>("username").await.unwrap())
                    .unwrap();
                depot.set_session(session);
                res.render(Redirect::other("/"));
            } else {
                res.render(Text::Html("login page"));
            }
        }

        #[handler]
        pub async fn logout(depot: &mut Depot, res: &mut Response) {
            if let Some(session) = depot.session_mut() {
                session.remove("username");
            }
            res.render(Redirect::other("/"));
        }

        #[handler]
        pub async fn home(depot: &mut Depot, res: &mut Response) {
            let mut content = r#"home"#.into();
            if let Some(session) = depot.session_mut()
                && let Some(username) = session.get::<String>("username")
            {
                content = username;
            }
            res.render(Text::Html(content));
        }

        let session_handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .build()
        .unwrap();
        let router = Router::new()
            .hoop(session_handler)
            .get(home)
            .push(Router::with_path("login").get(login).post(login))
            .push(Router::with_path("logout").get(logout));
        let service = Service::new(router);

        let response = TestClient::post("http://127.0.0.1:8698/login")
            .raw_form("username=salvo")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::SEE_OTHER));
        let cookie = response.headers().get(SET_COOKIE).unwrap();

        let mut response = TestClient::get("http://127.0.0.1:8698/")
            .add_header(COOKIE, cookie, true)
            .send(&service)
            .await;
        assert_eq!(response.take_string().await.unwrap(), "salvo");

        let response = TestClient::get("http://127.0.0.1:8698/logout")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::SEE_OTHER));

        let mut response = TestClient::get("http://127.0.0.1:8698/")
            .send(&service)
            .await;
        assert_eq!(response.take_string().await.unwrap(), "home");
    }

    #[test]
    fn test_verify_signature_rejects_non_ascii_at_digest_boundary() {
        // 43 ASCII bytes + a 2-byte UTF-8 codepoint puts byte 44 (the digest
        // length) inside the multi-byte char. `split_at` would panic; the
        // checked variant must reject the cookie cleanly.
        let handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .build()
        .unwrap();

        let malformed = "A".repeat(43) + "Ä" + "rest";
        assert_eq!(malformed.len(), 43 + 2 + 4);
        assert!(handler.verify_signature(&malformed).is_err());
    }

    #[test]
    fn test_verify_signature_rejects_short_value() {
        let handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .build()
        .unwrap();

        assert!(handler.verify_signature("too-short").is_err());
        assert!(handler.verify_signature("").is_err());
    }

    // Tests for HandlerBuilder
    #[test]
    fn test_handler_builder_new() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        );
        assert_eq!(builder.cookie_path, "/");
        assert_eq!(builder.cookie_name, "salvo.session.id");
        assert!(builder.cookie_domain.is_none());
        assert!(builder.save_unchanged);
        assert_eq!(builder.store_error_policy, StoreErrorPolicy::FailClosed);
        assert_eq!(builder.same_site_policy, SameSite::Lax);
        assert_eq!(
            builder.secure_cookie_policy,
            SecureCookiePolicy::AutoFromScheme
        );
        assert_eq!(builder.session_ttl, Some(Duration::from_secs(24 * 60 * 60)));
    }

    #[test]
    fn test_handler_builder_cookie_path() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .cookie_path("/custom");
        assert_eq!(builder.cookie_path, "/custom");
    }

    #[test]
    fn test_handler_builder_session_ttl() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .session_ttl(Some(Duration::from_secs(3600)));
        assert_eq!(builder.session_ttl, Some(Duration::from_secs(3600)));
    }

    #[test]
    fn test_handler_builder_session_ttl_none() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .session_ttl(None);
        assert!(builder.session_ttl.is_none());
    }

    #[test]
    fn prefixed_cookies_enforce_scope_and_secure() {
        let builder =
            || HandlerBuilder::new(MemoryStore::new(), &[42; 64]).cookie_name("__Host-id");
        assert!(builder().cookie_domain("example.com").build().is_err());
        assert!(builder().cookie_path("/app").build().is_err());
        for name in ["__Host-id", "__Secure-id"] {
            let handler = builder()
                .cookie_name(name)
                .secure_cookie(false)
                .build()
                .unwrap();
            assert_eq!(handler.secure_cookie_policy, SecureCookiePolicy::Always);
        }

        let host_handler = HandlerBuilder::new(MemoryStore::new(), &[42; 64])
            .cookie_domain("example.com")
            .cookie_path("/legacy")
            .host_prefixed()
            .build()
            .unwrap();
        assert_eq!(host_handler.cookie_name, "__Host-salvo.session.id");
        assert_eq!(host_handler.cookie_path, "/");
        assert_eq!(host_handler.cookie_domain, None);
        assert_eq!(
            host_handler.secure_cookie_policy,
            SecureCookiePolicy::Always
        );
    }

    #[test]
    fn without_signing_enforces_explicit_store_auth_capability_across_concrete_and_dynamic_stores()
    {
        use std::sync::Arc;

        use super::{
            AuthenticatedDynSessionStore, AuthenticatedDynStore, DynSessionStore, ServerSideStore,
            SessionResult, SessionStoreAuth, SignedCookieStore, StoreCapabilities,
        };

        // 1. Concrete unauthenticated `CookieStore` is rejected.
        let err = HandlerBuilder::without_signing(CookieStore::new())
            .build()
            .unwrap_err();
        assert!(
            err.to_string().contains("cookie authentication capability"),
            "unexpected error: {err}"
        );
        assert!(
            SessionHandler::without_signing(CookieStore::new())
                .build()
                .is_err()
        );

        // 2. Type-erased `Arc<dyn DynSessionStore>` wrapping `CookieStore` is ALSO rejected,
        //    whereas `Arc<dyn DynSessionStore>` wrapping server-side `MemoryStore` is accepted.
        let dyn_cookie: Arc<dyn DynSessionStore> = Arc::new(CookieStore::new());
        assert!(SessionHandler::without_signing(dyn_cookie).build().is_err());
        let dyn_memory: Arc<dyn DynSessionStore> = Arc::new(MemoryStore::new());
        assert!(SessionHandler::without_signing(dyn_memory).build().is_ok());

        // 3. `AuthenticatedDynStore` (and `Arc<dyn AuthenticatedDynSessionStore>::into()`)
        //    preserves explicit client-codec auth declarations (`SignedCookieStore` succeeds,
        //    `CookieStore` still fails).
        let auth_dyn_cookie = AuthenticatedDynStore::new(CookieStore::new());
        assert!(
            SessionHandler::without_signing(auth_dyn_cookie)
                .build()
                .is_err()
        );
        let auth_arc_signed: Arc<dyn AuthenticatedDynSessionStore> =
            Arc::new(SignedCookieStore::new([33_u8; 32]).unwrap());
        let auth_dyn_signed = AuthenticatedDynStore::from(auth_arc_signed);
        assert!(auth_dyn_signed.as_dyn().authenticates_cookie());
        assert!(
            SessionHandler::without_signing(auth_dyn_signed)
                .build()
                .is_ok()
        );

        // 4. `ServerSideStore` accepts server-side backends while still rejecting client codecs.
        assert!(
            SessionHandler::without_signing(ServerSideStore::new(CookieStore::new()))
                .build()
                .is_err()
        );
        assert!(
            SessionHandler::without_signing(ServerSideStore::new(MemoryStore::new()))
                .build()
                .is_ok()
        );

        // 5. Custom client-side wrapper/adapter without explicit `authenticates_cookie() == true`
        //    is rejected both concretely and through dynamic adapters.
        #[derive(Clone, Debug)]
        struct CustomClientAdapter(CookieStore);
        impl SessionStore for CustomClientAdapter {
            fn capabilities(&self) -> StoreCapabilities {
                SessionStore::capabilities(&self.0)
            }
            async fn load_session(&self, v: String) -> SessionResult<Option<Session>> {
                SessionStore::load_session(&self.0, v).await
            }
            async fn store_session(&self, s: Session) -> SessionResult<Option<String>> {
                SessionStore::store_session(&self.0, s).await
            }
        }
        impl SessionStoreAuth for CustomClientAdapter {}

        assert!(
            SessionHandler::without_signing(CustomClientAdapter(CookieStore::new()))
                .build()
                .is_err()
        );
        let dyn_custom: Arc<dyn DynSessionStore> =
            Arc::new(CustomClientAdapter(CookieStore::new()));
        assert!(SessionHandler::without_signing(dyn_custom).build().is_err());
        let auth_dyn_custom = AuthenticatedDynStore::new(CustomClientAdapter(CookieStore::new()));
        assert!(
            SessionHandler::without_signing(auth_dyn_custom)
                .build()
                .is_err()
        );

        // 6. Concrete server-side `MemoryStore` and `SignedCookieStore` succeed.
        assert!(
            SessionHandler::without_signing(MemoryStore::new())
                .build()
                .is_ok()
        );
        assert!(
            SessionHandler::without_signing(SignedCookieStore::new([44_u8; 32]).unwrap())
                .build()
                .is_ok()
        );
        #[cfg(feature = "encrypted-cookie")]
        assert!(
            SessionHandler::without_signing(super::EncryptedCookieStore::new([55_u8; 32]).unwrap())
                .build()
                .is_ok()
        );
        #[cfg(feature = "encrypted-cookie")]
        assert!(
            SessionHandler::without_signing(AuthenticatedDynStore::new(
                super::EncryptedCookieStore::new([55_u8; 32]).unwrap()
            ))
            .build()
            .is_ok()
        );
    }

    #[test]
    fn test_handler_builder_cookie_name() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .cookie_name("my_session");
        assert_eq!(builder.cookie_name, "my_session");
    }

    #[test]
    fn test_handler_builder_save_unchanged() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .save_unchanged(false);
        assert!(!builder.save_unchanged);
    }

    #[test]
    fn test_handler_builder_same_site_policy() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .same_site_policy(SameSite::None);
        assert_eq!(builder.same_site_policy, SameSite::None);
    }

    #[test]
    fn test_handler_builder_cookie_domain() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .cookie_domain("example.com");
        assert_eq!(builder.cookie_domain, Some("example.com".to_owned()));
    }

    #[test]
    fn test_handler_builder_fallback_keys() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .fallback_keys(vec![Key::from(
            b"fallbackfallbackfallbackfallbackfallbackfallbackfallbackfallback" as &[u8],
        )]);
        assert_eq!(builder.fallback_keys.len(), 1);
    }

    #[test]
    fn test_handler_builder_add_fallback_key() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .add_fallback_key(Key::from(
            b"fallbackfallbackfallbackfallbackfallbackfallbackfallbackfallback" as &[u8],
        ))
        .add_fallback_key(Key::from(
            b"anotherkeyanotherkeyanotherkeyanotherkeyanotherkeyanotherkeyanot" as &[u8],
        ));
        assert_eq!(builder.fallback_keys.len(), 2);
    }

    #[test]
    fn test_handler_builder_build() {
        let handler = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .build()
        .unwrap();
        assert_eq!(handler.cookie_path, "/");
        assert_eq!(handler.cookie_name, "salvo.session.id");
    }

    #[test]
    fn test_handler_builder_debug() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        );
        let debug_str = format!("{builder:?}");
        assert!(debug_str.contains("HandlerBuilder"));
        assert!(debug_str.contains("cookie_path"));
        assert!(debug_str.contains("cookie_name"));
    }

    #[test]
    fn test_handler_builder_chain() {
        let handler = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .cookie_path("/app")
        .cookie_name("app_session")
        .cookie_domain("app.example.com")
        .session_ttl(Some(Duration::from_secs(7200)))
        .save_unchanged(false)
        .same_site_policy(SameSite::Strict)
        .secure_cookie(true)
        .build()
        .unwrap();

        assert_eq!(handler.cookie_path, "/app");
        assert_eq!(handler.cookie_name, "app_session");
        assert_eq!(handler.cookie_domain, Some("app.example.com".to_owned()));
        assert_eq!(handler.session_ttl, Some(Duration::from_secs(7200)));
        assert!(!handler.save_unchanged);
        assert_eq!(handler.same_site_policy, SameSite::Strict);
        assert_eq!(handler.secure_cookie_policy, SecureCookiePolicy::Always);
    }

    #[test]
    fn test_handler_builder_secure_cookie_policy() {
        let builder = HandlerBuilder::new(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .secure_cookie_policy(SecureCookiePolicy::Never);

        assert_eq!(builder.secure_cookie_policy, SecureCookiePolicy::Never);
    }

    // Tests for SessionHandler
    #[test]
    fn test_session_handler_builder() {
        let handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .build()
        .unwrap();
        assert_eq!(handler.cookie_name, "salvo.session.id");
    }

    #[test]
    fn test_session_handler_debug() {
        let handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .build()
        .unwrap();
        let debug_str = format!("{handler:?}");
        assert!(debug_str.contains("SessionHandler"));
        assert!(debug_str.contains("cookie_path"));
    }

    // Tests for SessionDepotExt
    #[test]
    fn test_depot_set_session() {
        let mut depot = Depot::new();
        let session = Session::new();
        depot.set_session(session);
        assert!(depot.session().is_some());
    }

    #[test]
    fn test_depot_take_session() {
        let mut depot = Depot::new();
        let session = Session::new();
        depot.set_session(session);
        let taken = depot.take_session();
        assert!(taken.is_some());
        assert!(depot.session().is_none());
    }

    #[test]
    fn test_depot_session() {
        let mut depot = Depot::new();
        assert!(depot.session().is_none());

        depot.set_session(Session::new());
        assert!(depot.session().is_some());
    }

    #[test]
    fn test_depot_session_mut() {
        let mut depot = Depot::new();
        depot.set_session(Session::new());

        if let Some(session) = depot.session_mut() {
            session.insert("key", "value").unwrap();
        }

        if let Some(session) = depot.session() {
            assert_eq!(session.get::<String>("key"), Some("value".to_owned()));
        }
    }

    #[tokio::test]
    async fn cookie_store_logout_removes_the_cookie_without_server_side_deletion() {
        #[handler]
        async fn logout(depot: &mut Depot, res: &mut Response) {
            let session = depot.session_mut().unwrap();
            assert_eq!(session.get::<String>("user").as_deref(), Some("alice"));
            session.destroy();
            res.render("logged out");
        }

        let store = CookieStore::new();
        let mut session = Session::new();
        session.insert("user", "alice").unwrap();
        let value = store.store_session(session).await.unwrap().unwrap();
        let handler = SessionHandler::builder(store, &[42; 64])
            .cookie_path("/app")
            .build()
            .unwrap();
        let cookie = handler.build_cookie(false, value);
        let service = Service::new(Router::with_path("app").hoop(handler).get(logout));
        let mut response = TestClient::get("http://localhost/app")
            .add_header(
                COOKIE,
                format!("{}={}", cookie.name(), cookie.value()),
                true,
            )
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "logged out");
        let removal = response
            .headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(removal.contains("Max-Age=0"));
        assert!(removal.contains("Path=/app"));
    }

    // Tests for session with destroyed state
    #[tokio::test]
    async fn test_session_destroy() {
        #[handler]
        pub async fn destroy_session(depot: &mut Depot, res: &mut Response) {
            if let Some(session) = depot.session_mut() {
                session.destroy();
            }
            res.render("destroyed");
        }

        let session_handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .build()
        .unwrap();

        let router = Router::new()
            .hoop(session_handler)
            .push(Router::with_path("destroy").get(destroy_session));
        let service = Service::new(router);

        let response = TestClient::get("http://127.0.0.1:8698/destroy")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
    }

    #[tokio::test]
    async fn test_session_destroy_preserves_cookie_path_and_domain() {
        #[handler]
        pub async fn destroy_session(depot: &mut Depot) {
            if let Some(session) = depot.session_mut() {
                session.destroy();
            }
        }

        let session_handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .cookie_domain("example.com")
        .cookie_path("/app")
        .build()
        .unwrap();

        let router = Router::new()
            .hoop(session_handler)
            .push(Router::with_path("destroy").get(destroy_session));
        let service = Service::new(router);

        let response = TestClient::get("http://127.0.0.1:8698/destroy")
            .add_header(COOKIE, "salvo.session.id=stale", true)
            .send(&service)
            .await;

        let cookie = response
            .headers()
            .get(SET_COOKIE)
            .expect("set-cookie header")
            .to_str()
            .expect("set-cookie should be valid");
        assert!(cookie.starts_with("salvo.session.id="));
        assert!(cookie.contains("Max-Age=0"));
        assert!(cookie.contains("Path=/app"));
        assert!(cookie.contains("Domain=example.com"));
    }

    #[tokio::test]
    async fn test_session_can_force_secure_cookie_behind_tls_terminator() {
        #[handler]
        pub async fn index() -> &'static str {
            "ok"
        }

        let session_handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .secure_cookie(true)
        .build()
        .unwrap();

        let router = Router::new().hoop(session_handler).get(index);
        let service = Service::new(router);

        let response = TestClient::get("http://127.0.0.1:8698/")
            .send(&service)
            .await;
        let cookie = response
            .headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cookie.contains("Secure"));
    }

    #[tokio::test]
    async fn test_session_same_site_none_forces_secure_cookie() {
        #[handler]
        pub async fn index() -> &'static str {
            "ok"
        }

        let session_handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .same_site_policy(SameSite::None)
        .secure_cookie(false)
        .build()
        .unwrap();

        let router = Router::new().hoop(session_handler).get(index);
        let service = Service::new(router);

        let response = TestClient::get("http://127.0.0.1:8698/")
            .send(&service)
            .await;
        let cookie = response
            .headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cookie.contains("SameSite=None"));
        assert!(cookie.contains("Secure"));
    }

    #[tokio::test]
    async fn save_unchanged_false_skips_new_readers_and_renews_existing_sessions() {
        #[handler]
        async fn visit(req: &mut Request, depot: &mut Depot) -> &'static str {
            let session = depot.session_mut().unwrap();
            assert!(session.expiry().is_some());
            match req.uri().path() {
                "/write" => session.insert("value", 1).unwrap(),
                "/expiry" => session.expire_in(Duration::from_secs(60)),
                _ => {}
            }
            "ok"
        }
        let store = MemoryStore::new();
        let handler = SessionHandler::builder(store.clone(), &[7; 64])
            .save_unchanged(false)
            .build()
            .unwrap();
        let mut existing = Session::new();
        existing.expire_in(Duration::from_secs(60));
        let old_expiry = existing.expiry();
        let id = store.store_session(existing).await.unwrap().unwrap();
        let signed = handler.build_cookie(false, id.clone());
        let service = Service::new(Router::with_path("{*path}").hoop(handler).get(visit));

        let read = TestClient::get("http://localhost/read")
            .send(&service)
            .await;
        assert_eq!(read.status_code, Some(StatusCode::OK));
        assert!(!read.headers().contains_key(SET_COOKIE));
        assert_eq!(store.count().await, 1);

        for (path, count) in [("write", 2), ("expiry", 3)] {
            let res = TestClient::get(format!("http://localhost/{path}"))
                .send(&service)
                .await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            assert!(res.headers().contains_key(SET_COOKIE));
            assert_eq!(store.count().await, count);
        }

        let res = TestClient::get("http://localhost/read")
            .add_header(
                COOKIE,
                format!("{}={}", signed.name(), signed.value()),
                true,
            )
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert!(!res.headers().contains_key(SET_COOKIE));
        assert_eq!(store.count().await, 3);
        let renewed = store.load_session(id).await.unwrap().unwrap();
        assert!(renewed.expiry() > old_expiry);
    }

    // Tests for session data persistence
    #[tokio::test]
    async fn test_session_data_persistence() {
        #[handler]
        pub async fn set_data(depot: &mut Depot, res: &mut Response) {
            if let Some(session) = depot.session_mut() {
                session.insert("counter", 1).unwrap();
            }
            res.render("set");
        }

        #[handler]
        pub async fn get_data(depot: &mut Depot, res: &mut Response) {
            let counter = if let Some(session) = depot.session() {
                session.get::<i32>("counter").unwrap_or(0)
            } else {
                0
            };
            res.render(format!("{counter}"));
        }

        let session_handler = SessionHandler::builder(
            MemoryStore::new(),
            b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab",
        )
        .build()
        .unwrap();

        let router = Router::new()
            .hoop(session_handler)
            .push(Router::with_path("set").get(set_data))
            .push(Router::with_path("get").get(get_data));
        let service = Service::new(router);

        // Set data
        let response = TestClient::get("http://127.0.0.1:8698/set")
            .send(&service)
            .await;
        let cookie = response.headers().get(SET_COOKIE).unwrap();

        // Get data with same session
        let mut response = TestClient::get("http://127.0.0.1:8698/get")
            .add_header(COOKIE, cookie, true)
            .send(&service)
            .await;
        assert_eq!(response.take_string().await.unwrap(), "1");
    }

    #[test]
    fn taking_a_replacement_preserves_only_the_loaded_cleanup_target() {
        let loaded = Session::new();
        let id = loaded.id();
        let mut depot = Depot::new();
        depot.insert_typed(SessionState {
            loaded_id: Some(id.clone()),
            current: Some(loaded),
            replaced: None,
        });
        depot
            .set_session(Session::new())
            .set_session(Session::new());
        assert!(depot.take_session().is_some());
        let state = depot.remove_typed::<SessionState>().ok().unwrap();
        let (action, cleanup) = state.finish(true);
        assert!(matches!(action, SessionAction::Keep));
        assert_eq!(cleanup.unwrap().id(), id);
    }

    // Test for BASE64_DIGEST_LEN constant
    #[test]
    fn test_base64_digest_len() {
        assert_eq!(BASE64_DIGEST_LEN, 44);
    }

    #[tokio::test]
    async fn shadowed_invalid_or_expired_cookies_do_not_hide_valid_session() {
        #[handler]
        async fn whoami(depot: &mut Depot) -> String {
            depot
                .session()
                .and_then(|session| session.get::<String>("user"))
                .unwrap_or_else(|| "anonymous".to_owned())
        }

        let store = MemoryStore::new();
        let secret = b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab";
        let handler = SessionHandler::builder(store.clone(), secret)
            .cookie_name("__Host-session")
            .build()
            .unwrap();

        let mut valid_session = Session::new();
        valid_session.insert("user", "alice").unwrap();
        let valid_raw = store.store_session(valid_session).await.unwrap().unwrap();
        let valid_cookie = handler.build_cookie(true, valid_raw.clone());

        let mut expired_session = Session::new();
        expired_session.expire_in(Duration::ZERO);
        let expired_raw = store.store_session(expired_session).await.unwrap().unwrap();
        let expired_cookie = handler.build_cookie(true, expired_raw);

        let service = Service::new(Router::new().hoop(handler).get(whoami));

        for header_val in [
            format!(
                "__Host-session=forged; __Host-session={}",
                valid_cookie.value()
            ),
            format!(
                "__Host-session={}; __Host-session=forged",
                valid_cookie.value()
            ),
            format!(
                "__Host-session={}; __Host-session={}",
                expired_cookie.value(),
                valid_cookie.value()
            ),
            // Percent-encoded cookie names must not alias `__Host-session`.
            format!(
                "__%48ost-session={}; __Host-session=forged",
                valid_cookie.value()
            ),
        ] {
            let is_encoded_name_test = header_val.starts_with("__%48ost");
            let mut res = TestClient::get("https://localhost/")
                .add_header(COOKIE, header_val, true)
                .send(&service)
                .await;
            let body = res.take_string().await.unwrap();
            if is_encoded_name_test {
                assert_eq!(body, "anonymous");
            } else {
                assert_eq!(body, "alice");
                assert!(
                    store
                        .load_session(valid_raw.clone())
                        .await
                        .unwrap()
                        .is_some(),
                    "valid session must remain intact in store"
                );
            }
        }
    }

    #[tokio::test]
    async fn set_session_destroys_replaced_persisted_session_in_store() {
        #[handler]
        async fn rotate_on_login(depot: &mut Depot) -> &'static str {
            let mut fresh = Session::new();
            fresh.insert("user", "bob").unwrap();
            depot.set_session(Session::new());
            depot.set_session(fresh);
            "logged-in"
        }

        let store = MemoryStore::new();
        let secret = b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab";
        let handler = SessionHandler::builder(store.clone(), secret)
            .build()
            .unwrap();

        let mut pre_login = Session::new();
        pre_login.insert("anon", true).unwrap();
        let pre_login_raw = store.store_session(pre_login).await.unwrap().unwrap();
        let pre_login_cookie = handler.build_cookie(false, pre_login_raw.clone());

        let service = Service::new(Router::new().hoop(handler).post(rotate_on_login));
        let res = TestClient::post("http://localhost/")
            .add_header(
                COOKIE,
                format!("{}={}", pre_login_cookie.name(), pre_login_cookie.value()),
                true,
            )
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert!(res.headers().contains_key(SET_COOKIE));
        assert!(
            store.load_session(pre_login_raw).await.unwrap().is_none(),
            "replaced pre-login session must be destroyed from the store"
        );
        assert_eq!(store.count().await, 1);
    }

    #[tokio::test]
    async fn upstream_cookie_jar_edits_override_raw_cookie_header() {
        #[handler]
        async fn whoami(depot: &mut Depot) -> String {
            depot
                .session()
                .and_then(|session| session.get::<String>("user"))
                .unwrap_or_else(|| "anonymous".to_owned())
        }

        #[handler]
        async fn remove_cookie_hoop(req: &mut Request) {
            req.cookies_mut().remove(Cookie::from("salvo.session.id"));
        }

        #[handler]
        async fn clear_jar_hoop(req: &mut Request) {
            *req.cookies_mut() = cookie::CookieJar::new();
        }

        struct ReplaceCookieHoop {
            replacement: Cookie<'static>,
        }

        #[async_trait]
        impl Handler for ReplaceCookieHoop {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                _res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                req.cookies_mut().add(self.replacement.clone());
            }
        }

        let store = MemoryStore::new();
        let secret = b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab";
        let make_handler = || {
            SessionHandler::builder(store.clone(), secret)
                .build()
                .unwrap()
        };
        let handler = make_handler();

        let mut alice = Session::new();
        alice.insert("user", "alice").unwrap();
        let alice_raw = store.store_session(alice).await.unwrap().unwrap();
        let alice_cookie = handler.build_cookie(false, alice_raw);

        let mut bob = Session::new();
        bob.insert("user", "bob").unwrap();
        let bob_raw = store.store_session(bob).await.unwrap().unwrap();
        let bob_cookie = handler.build_cookie(false, bob_raw);

        let header_val = format!("{}={}", alice_cookie.name(), alice_cookie.value());

        // 1. Upstream `remove` suppresses loading from the raw Cookie header.
        let remove_service = Service::new(
            Router::new()
                .hoop(remove_cookie_hoop)
                .hoop(make_handler())
                .get(whoami),
        );
        let mut res = TestClient::get("http://localhost/")
            .add_header(COOKIE, header_val.clone(), true)
            .send(&remove_service)
            .await;
        assert_eq!(res.take_string().await.unwrap(), "anonymous");

        // 2. Upstream jar reset (`CookieJar::new()`) also suppresses raw header loading.
        let clear_service = Service::new(
            Router::new()
                .hoop(clear_jar_hoop)
                .hoop(make_handler())
                .get(whoami),
        );
        let mut res = TestClient::get("http://localhost/")
            .add_header(COOKIE, header_val.clone(), true)
            .send(&clear_service)
            .await;
        assert_eq!(res.take_string().await.unwrap(), "anonymous");

        // 3. Upstream `add` replaces the raw header cookie with the new cookie value.
        let replace_service = Service::new(
            Router::new()
                .hoop(ReplaceCookieHoop {
                    replacement: Cookie::new("salvo.session.id", bob_cookie.value().to_owned()),
                })
                .hoop(handler)
                .get(whoami),
        );
        let mut res = TestClient::get("http://localhost/")
            .add_header(COOKIE, header_val, true)
            .send(&replace_service)
            .await;
        assert_eq!(res.take_string().await.unwrap(), "bob");
    }

    #[tokio::test]
    async fn restoring_original_session_after_temporary_set_session_preserves_store_entry() {
        #[handler]
        async fn swap_and_restore(depot: &mut Depot) -> String {
            let original = depot.session().unwrap().clone();
            let mut temporary = Session::new();
            temporary.insert("user", "temp").unwrap();
            depot.set_session(temporary);
            depot.set_session(original);
            depot
                .session()
                .and_then(|s| s.get::<String>("user"))
                .unwrap_or_default()
        }

        #[handler]
        async fn whoami(depot: &mut Depot) -> String {
            depot
                .session()
                .and_then(|s| s.get::<String>("user"))
                .unwrap_or_else(|| "anonymous".to_owned())
        }

        for save_unchanged in [true, false] {
            let store = MemoryStore::new();
            let secret = b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab";
            let handler = SessionHandler::builder(store.clone(), secret)
                .save_unchanged(save_unchanged)
                .build()
                .unwrap();

            let mut alice = Session::new();
            alice.insert("user", "alice").unwrap();
            let alice_raw = store.store_session(alice).await.unwrap().unwrap();
            let alice_cookie = handler.build_cookie(false, alice_raw);
            let initial_cookie = format!("{}={}", alice_cookie.name(), alice_cookie.value());

            let service = Service::new(
                Router::new()
                    .hoop(handler)
                    .push(Router::with_path("swap").post(swap_and_restore))
                    .push(Router::with_path("whoami").get(whoami)),
            );

            let mut swap_res = TestClient::post("http://localhost/swap")
                .add_header(COOKIE, initial_cookie.clone(), true)
                .send(&service)
                .await;
            assert_eq!(swap_res.take_string().await.unwrap(), "alice");

            let next_cookie = swap_res
                .headers()
                .get(SET_COOKIE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                .map(str::to_owned)
                .unwrap_or(initial_cookie);

            let mut follow_up = TestClient::get("http://localhost/whoami")
                .add_header(COOKIE, next_cookie, true)
                .send(&service)
                .await;
            assert_eq!(
                follow_up.take_string().await.unwrap(),
                "alice",
                "save_unchanged={save_unchanged}"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_revocation_during_readonly_request_preserves_response_under_fail_closed() {
        struct ConcurrentRevokeDashboard {
            store: MemoryStore,
            raw_cookie: String,
        }

        #[async_trait]
        impl Handler for ConcurrentRevokeDashboard {
            async fn handle(
                &self,
                _req: &mut Request,
                depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                // Simulate another tab completing logout while this read-only request
                // (whose sliding TTL was bumped by middleware) is in flight.
                let loaded_elsewhere = self
                    .store
                    .load_session(self.raw_cookie.clone())
                    .await
                    .unwrap()
                    .unwrap();
                self.store.destroy_session(loaded_elsewhere).await.unwrap();

                let user: String = depot.session().unwrap().get("user").unwrap();
                res.render(format!("dashboard:{user}"));
            }
        }

        let store = MemoryStore::new();
        let secret = b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab";
        let handler = SessionHandler::builder(store.clone(), secret)
            .store_error_policy(StoreErrorPolicy::FailClosed)
            .build()
            .unwrap();

        let mut alice = Session::new();
        alice.insert("user", "alice").unwrap();
        let alice_raw = store.store_session(alice).await.unwrap().unwrap();
        let alice_cookie = handler.build_cookie(false, alice_raw.clone());

        let service = Service::new(Router::new().hoop(handler).get(ConcurrentRevokeDashboard {
            store: store.clone(),
            raw_cookie: alice_raw.clone(),
        }));

        let mut res = TestClient::get("http://localhost/")
            .add_header(
                COOKIE,
                format!("{}={}", alice_cookie.name(), alice_cookie.value()),
                true,
            )
            .send(&service)
            .await;

        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(res.take_string().await.unwrap(), "dashboard:alice");
        assert!(!res.headers().contains_key(SET_COOKIE));
        assert!(
            store.load_session(alice_raw).await.unwrap().is_none(),
            "revoked session must not be resurrected"
        );
    }

    #[tokio::test]
    async fn incompatible_signed_cookie_format_falls_back_cleanly_under_fail_closed() {
        #[handler]
        async fn whoami(depot: &mut Depot) -> String {
            depot
                .session()
                .and_then(|s| s.get::<String>("user"))
                .unwrap_or_else(|| "anonymous".to_owned())
        }

        let secret = b"secretabsecretabsecretabsecretabsecretabsecretabsecretabsecretab";
        let legacy_cookie_handler = SessionHandler::builder(CookieStore::new(), secret)
            .save_unchanged(false)
            .build()
            .unwrap();
        let mut legacy_session = Session::new();
        legacy_session.insert("user", "legacy").unwrap();
        let legacy_raw = CookieStore::new()
            .store_session(legacy_session)
            .await
            .unwrap()
            .unwrap();
        let legacy_signed = legacy_cookie_handler.build_cookie(false, legacy_raw);

        let memory_store = MemoryStore::new();
        let mut alice = Session::new();
        alice.insert("user", "alice").unwrap();
        let alice_raw = memory_store.store_session(alice).await.unwrap().unwrap();

        let server_handler = SessionHandler::builder(memory_store, secret)
            .save_unchanged(false)
            .store_error_policy(StoreErrorPolicy::FailClosed)
            .build()
            .unwrap();
        let alice_signed = server_handler.build_cookie(false, alice_raw);
        let service = Service::new(Router::new().hoop(server_handler).get(whoami));

        // 1. Standalone legacy CookieStore token degrades to anonymous instead of HTTP 503.
        let mut res = TestClient::get("http://localhost/")
            .add_header(
                COOKIE,
                format!("{}={}", legacy_signed.name(), legacy_signed.value()),
                true,
            )
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(res.take_string().await.unwrap(), "anonymous");

        // 2. Shadowing legacy CookieStore token does not block a valid server session cookie.
        let mut res = TestClient::get("http://localhost/")
            .add_header(
                COOKIE,
                format!(
                    "{}={}; {}={}",
                    legacy_signed.name(),
                    legacy_signed.value(),
                    alice_signed.name(),
                    alice_signed.value()
                ),
                true,
            )
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(res.take_string().await.unwrap(), "alice");
    }
}
