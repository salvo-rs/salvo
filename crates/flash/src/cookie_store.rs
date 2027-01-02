use std::fmt::{self, Debug, Formatter};
use std::time::{SystemTime, UNIX_EPOCH};

use salvo_core::http::SecureCookiePolicy;
use salvo_core::http::cookie::time::Duration;
use salvo_core::http::cookie::{Cookie, CookieJar, Key, SameSite};
use salvo_core::{Depot, Request, Response};
use serde::{Deserialize, Serialize};

use super::{Flash, FlashHandler, FlashStore};

const MAX_FLASH_COOKIE_BYTES: usize = 4096;

#[derive(Serialize)]
struct SignedFlashPayloadRef<'a> {
    name: &'a str,
    flash: &'a Flash,
    expires_at_unix: Option<i64>,
}

#[derive(Deserialize)]
struct SignedFlashPayload {
    name: String,
    flash: Flash,
    expires_at_unix: Option<i64>,
}

fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Stores flash messages in a signed cookie. The signature covers the cookie
/// name, the messages, and a server-verified expiration timestamp when
/// `max_age` is positive. Older cookies without this envelope are ignored.
/// Signing does not hide the contents from the client.
#[non_exhaustive]
pub struct CookieStore {
    /// The cookie max age.
    pub max_age: Duration,
    /// The cookie same site.
    pub same_site: SameSite,
    /// Policy for deciding whether flash cookies include `Secure`.
    pub secure_cookie_policy: SecureCookiePolicy,
    /// The cookie http only.
    pub http_only: bool,
    /// The cookie path.
    pub path: String,
    /// The cookie name.
    pub name: String,
    key: Key,
}
impl Debug for CookieStore {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CookieStore")
            .field("max_age", &self.max_age)
            .field("same_site", &self.same_site)
            .field("secure_cookie_policy", &self.secure_cookie_policy)
            .field("http_only", &self.http_only)
            .field("path", &self.path)
            .field("name", &self.name)
            .field("key", &"<redacted>")
            .finish()
    }
}
impl Default for CookieStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CookieStore {
    /// Create a new `CookieStore` with a randomly generated per-process signing key.
    ///
    /// For multi-instance / rolling-deploy production services, prefer [`Self::with_key`]
    /// or [`Self::host_prefixed`] with a stable shared [`Key`] so flash cookies remain
    /// verifiable across restarts and replicas.
    #[must_use]
    pub fn new() -> Self {
        Self::with_key(Key::generate())
    }

    /// Creates a `CookieStore` using an explicit signing [`Key`] shared across application
    /// restarts and replicas.
    #[must_use]
    pub fn with_key(key: Key) -> Self {
        Self {
            max_age: Duration::seconds(60),
            same_site: SameSite::Lax,
            secure_cookie_policy: SecureCookiePolicy::AutoFromScheme,
            http_only: true,
            path: "/".into(),
            name: "salvo.flash".into(),
            key,
        }
    }

    /// Creates a hardened host-prefixed `CookieStore` (`__Host-salvo.flash`, `Path=/`,
    /// `SecureCookiePolicy::Always`, `HttpOnly`, `SameSite=Lax`) using an explicit [`Key`].
    ///
    /// Recommended for HTTPS deployments (including behind TLS-terminating reverse proxies
    /// that forward plain HTTP to Salvo): always emits the `Secure` attribute and prevents
    /// sibling subdomains from tossing forged flash cookies.
    #[must_use]
    pub fn host_prefixed(key: Key) -> Self {
        Self::with_key(key)
            .name("__Host-salvo.flash")
            .path("/")
            .secure_cookie_policy(SecureCookiePolicy::Always)
    }

    /// Sets cookie name. `__Host-` forces the root path. Both `__Host-`
    /// and `__Secure-` force Secure on issue and removal.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Sets cookie max_age.
    #[must_use]
    pub fn max_age(mut self, max_age: Duration) -> Self {
        self.max_age = max_age;
        self
    }

    /// Sets cookie same site.
    #[must_use]
    pub fn same_site(mut self, same_site: SameSite) -> Self {
        self.same_site = same_site;
        self
    }

    /// Forces the `Secure` attribute for flash cookies.
    ///
    /// By default this is detected from the request URI scheme. Use this option in
    /// production when TLS is terminated before the Salvo application.
    #[must_use]
    pub fn secure(mut self, secure: bool) -> Self {
        self.secure_cookie_policy = SecureCookiePolicy::from_bool(secure);
        self
    }

    /// Sets the policy used to decide whether flash cookies include `Secure`.
    ///
    /// The default policy is [`SecureCookiePolicy::AutoFromScheme`]. `SameSite::None`
    /// flash cookies are always sent with `Secure`.
    #[must_use]
    pub fn secure_cookie_policy(mut self, policy: SecureCookiePolicy) -> Self {
        self.secure_cookie_policy = policy;
        self
    }

    /// Sets cookie http only.
    #[must_use]
    pub fn http_only(mut self, http_only: bool) -> Self {
        self.http_only = http_only;
        self
    }

    /// Sets cookie path.
    #[must_use]
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// Sets the key used to sign flash cookies.
    ///
    /// Use a stable key shared by all application instances when flash messages
    /// must survive restarts or load-balancing across multiple processes.
    #[must_use]
    pub fn key(mut self, key: Key) -> Self {
        self.key = key;
        self
    }

    /// Converts this store into a `FlashHandler`.
    #[must_use]
    pub fn into_handler(self) -> FlashHandler<Self> {
        FlashHandler::new(self)
    }

    fn sign_cookie(&self, cookie: Cookie<'static>) -> Cookie<'static> {
        let mut jar = CookieJar::new();
        jar.signed_mut(&self.key).add(cookie);
        jar.get(&self.name)
            .cloned()
            .expect("signed cookie should be present in jar")
    }

    fn secure_for_request(&self, req: &Request) -> bool {
        self.name.starts_with("__Host-")
            || self.name.starts_with("__Secure-")
            || self.same_site == SameSite::None
            || self.secure_cookie_policy.is_secure(req)
    }

    fn cookie_path(&self) -> String {
        if self.name.starts_with("__Host-") {
            "/".to_owned()
        } else {
            self.path.clone()
        }
    }

    fn clear_cookie(&self, secure: bool) -> Cookie<'static> {
        Cookie::build((self.name.clone(), ""))
            .max_age(Duration::seconds(0))
            .same_site(self.same_site)
            .secure(secure)
            .http_only(self.http_only)
            .path(self.cookie_path())
            .build()
    }

    fn compute_expires_at_unix(&self) -> Option<i64> {
        if !self.max_age.is_positive() {
            return None;
        }
        let ttl = std::time::Duration::try_from(self.max_age).ok()?;
        let deadline = SystemTime::now().checked_add(ttl)?;
        let since_epoch = deadline.duration_since(UNIX_EPOCH).ok()?;
        let secs = since_epoch
            .as_secs()
            .saturating_add(u64::from(since_epoch.subsec_nanos() > 0));
        Some(i64::try_from(secs).unwrap_or(i64::MAX))
    }

    fn encode_payload(&self, flash: &Flash, expires_at_unix: Option<i64>) -> String {
        serde_json::to_string(&SignedFlashPayloadRef {
            name: &self.name,
            flash,
            expires_at_unix,
        })
        .unwrap_or_default()
    }

    fn verify_and_parse_value(&self, value: &str) -> Option<Flash> {
        self.verify_and_parse_value_at(value, current_unix_timestamp())
    }

    fn verify_and_parse_value_at(&self, value: &str, now_unix: i64) -> Option<Flash> {
        let mut jar = CookieJar::new();
        jar.add_original(Cookie::new(self.name.clone(), value.to_owned()));
        let cookie = jar.signed(&self.key).get(&self.name)?;
        match serde_json::from_str::<SignedFlashPayload>(cookie.value()) {
            Ok(payload) if payload.name == self.name => {
                if self.max_age.is_positive() {
                    let expires_at = payload.expires_at_unix?;
                    if now_unix > expires_at {
                        return None;
                    }
                } else if let Some(expires_at) = payload.expires_at_unix
                    && now_unix > expires_at
                {
                    return None;
                }
                Some(payload.flash)
            }
            Ok(_) => None,
            Err(e) => {
                tracing::error!(error = ?e, "deserialize flash cookie failed");
                None
            }
        }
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

impl FlashStore for CookieStore {
    async fn load_flash(&self, req: &mut Request, _depot: &mut Depot) -> Option<Flash> {
        const MAX_COOKIE_CANDIDATES: usize = 8;

        let has_delta = req
            .cookies()
            .delta()
            .any(|cookie| cookie.name() == self.name);
        if has_delta || !req.headers().contains_key(salvo_core::http::header::COOKIE) {
            let value = req.cookies().get(&self.name)?.value();
            return self.verify_and_parse_value(value);
        }

        // Check bounded raw `Cookie` header candidates in First-Wins wire order
        // (respecting upstream `CookieJar` edits if the jar diverges from the
        // first wire occurrence). While user agents serialize longer-path cookies
        // first (RFC 6265 §5.4), RFC 6265 §4.2.2 advises not relying on duplicate
        // serialization order for security (use `__Host-` prefixes or distinct
        // names/keys); verifying bounded candidates prevents unauthenticated
        // duplicates from shadowing a validly signed flash cookie.
        let mut candidates: Vec<String> = Vec::new();
        let mut first_header_value: Option<String> = None;
        for header in req.headers().get_all(salvo_core::http::header::COOKIE) {
            let Ok(header) = header.to_str() else {
                continue;
            };
            for pair in header.split(';').map(str::trim) {
                let Ok(cookie) = Cookie::parse(pair) else {
                    continue;
                };
                if cookie.name() != self.name {
                    continue;
                }
                let Some(decoded_value) = decode_cookie_value(cookie.value()) else {
                    continue;
                };
                if first_header_value.is_none() {
                    first_header_value = Some(decoded_value.clone());
                }
                if candidates.len() < MAX_COOKIE_CANDIDATES
                    && !candidates.contains(&decoded_value)
                {
                    candidates.push(decoded_value);
                }
            }
        }

        let jar_value = req.cookies().get(&self.name).map(Cookie::value);
        if jar_value != first_header_value.as_deref() {
            return jar_value.and_then(|value| self.verify_and_parse_value(value));
        }

        for candidate in &candidates {
            if let Some(flash) = self.verify_and_parse_value(candidate) {
                return Some(flash);
            }
        }
        None
    }
    async fn save_flash(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        flash: Flash,
    ) {
        let secure = self.secure_for_request(req);
        let value = self.encode_payload(&flash, self.compute_expires_at_unix());
        let cookie = Cookie::build((self.name.clone(), value))
            .max_age(self.max_age)
            .path(self.cookie_path())
            .same_site(self.same_site)
            .secure(secure)
            .http_only(self.http_only)
            .build();
        let signed = self.sign_cookie(cookie);
        let encoded_bytes = signed.encoded().to_string().len();
        if encoded_bytes > MAX_FLASH_COOKIE_BYTES {
            tracing::warn!(
                cookie_name = %self.name,
                cookie_bytes = encoded_bytes,
                max_bytes = MAX_FLASH_COOKIE_BYTES,
                "flash cookie exceeds maximum browser cookie size; clearing cookie instead"
            );
            res.add_cookie(self.clear_cookie(secure));
            return;
        }
        res.add_cookie(signed);
    }
    async fn clear_flash(&self, req: &mut Request, _depot: &mut Depot, res: &mut Response) {
        res.add_cookie(self.clear_cookie(self.secure_for_request(req)));
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::test::TestClient;

    use super::*;

    #[test]
    fn prefixed_cookies_use_secure_scope_for_removal() {
        for (name, path) in [("__Host-flash", "/"), ("__Secure-flash", "/app")] {
            let store = CookieStore::new().name(name).path("/app").secure(false);
            let cookie = store.clear_cookie(store.secure_for_request(&Request::default()));
            assert_eq!(cookie.secure(), Some(true));
            assert_eq!(cookie.path(), Some(path));
        }
    }

    #[test]
    fn test_cookie_store_new() {
        let store = CookieStore::new();
        assert_eq!(store.max_age, Duration::seconds(60));
        assert_eq!(store.same_site, SameSite::Lax);
        assert_eq!(
            store.secure_cookie_policy,
            SecureCookiePolicy::AutoFromScheme
        );
        assert!(store.http_only);
        assert_eq!(store.path, "/");
        assert_eq!(store.name, "salvo.flash");
    }

    #[test]
    fn test_cookie_store_default() {
        let store = CookieStore::default();
        assert_eq!(store.name, "salvo.flash");
        assert_eq!(store.path, "/");
    }

    #[test]
    fn test_cookie_store_name() {
        let store = CookieStore::new().name("custom_flash");
        assert_eq!(store.name, "custom_flash");
    }

    #[test]
    fn test_cookie_store_max_age() {
        let store = CookieStore::new().max_age(Duration::seconds(120));
        assert_eq!(store.max_age, Duration::seconds(120));
    }

    #[test]
    fn test_cookie_store_same_site() {
        let store = CookieStore::new().same_site(SameSite::Strict);
        assert_eq!(store.same_site, SameSite::Strict);
    }

    #[test]
    fn test_cookie_store_same_site_none() {
        let store = CookieStore::new().same_site(SameSite::None);
        assert_eq!(store.same_site, SameSite::None);
    }

    #[test]
    fn test_cookie_store_secure() {
        let store = CookieStore::new().secure(true);
        assert_eq!(store.secure_cookie_policy, SecureCookiePolicy::Always);

        let store = CookieStore::new().secure(false);
        assert_eq!(store.secure_cookie_policy, SecureCookiePolicy::Never);
    }

    #[test]
    fn test_cookie_store_secure_cookie_policy() {
        let store = CookieStore::new().secure_cookie_policy(SecureCookiePolicy::Never);
        assert_eq!(store.secure_cookie_policy, SecureCookiePolicy::Never);
    }

    #[test]
    fn test_cookie_store_http_only() {
        let store = CookieStore::new().http_only(false);
        assert!(!store.http_only);
    }

    #[test]
    fn test_cookie_store_path() {
        let store = CookieStore::new().path("/app");
        assert_eq!(store.path, "/app");
    }

    #[test]
    fn test_cookie_store_into_handler() {
        let store = CookieStore::new();
        let handler = store.into_handler();
        assert!(handler.minimum_level.is_none());
    }

    #[test]
    fn test_cookie_store_chain_config() {
        let store = CookieStore::new()
            .name("my_flash")
            .max_age(Duration::seconds(300))
            .same_site(SameSite::Strict)
            .secure(true)
            .http_only(false)
            .path("/dashboard");

        assert_eq!(store.name, "my_flash");
        assert_eq!(store.max_age, Duration::seconds(300));
        assert_eq!(store.same_site, SameSite::Strict);
        assert_eq!(store.secure_cookie_policy, SecureCookiePolicy::Always);
        assert!(!store.http_only);
        assert_eq!(store.path, "/dashboard");
    }

    #[test]
    fn test_cookie_store_debug() {
        let store = CookieStore::new();
        let debug_str = format!("{store:?}");
        assert!(debug_str.contains("CookieStore"));
        assert!(debug_str.contains("max_age"));
        assert!(debug_str.contains("same_site"));
        assert!(debug_str.contains("http_only"));
        assert!(debug_str.contains("path"));
        assert!(debug_str.contains("name"));
    }

    #[tokio::test]
    async fn test_cookie_store_loads_signed_flash() {
        let store = CookieStore::new().key(Key::generate());
        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut flash = Flash::default();
        flash.success("saved");

        store
            .save_flash(&mut req, &mut depot, &mut res, flash)
            .await;

        let cookie = res.cookie(&store.name).unwrap().clone();
        let mut next_req = Request::new();
        next_req.cookies_mut().add(cookie);

        let loaded = store.load_flash(&mut next_req, &mut depot).await.unwrap();
        assert_eq!(loaded.0.len(), 1);
        assert_eq!(loaded.0[0].value, "saved");
    }

    #[tokio::test]
    async fn test_cookie_store_infers_secure_from_https_scheme() {
        let store = CookieStore::new().key(Key::generate());
        let mut req = TestClient::get("https://example.com/").build();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut flash = Flash::default();
        flash.success("saved");

        store
            .save_flash(&mut req, &mut depot, &mut res, flash)
            .await;

        let cookie = res.cookie(&store.name).unwrap();
        assert_eq!(cookie.secure(), Some(true));
    }

    #[tokio::test]
    async fn test_cookie_store_secure_policy_can_force_secure() {
        let store = CookieStore::new()
            .key(Key::generate())
            .secure_cookie_policy(SecureCookiePolicy::Always);
        let mut req = TestClient::get("http://example.com/").build();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut flash = Flash::default();
        flash.success("saved");

        store
            .save_flash(&mut req, &mut depot, &mut res, flash)
            .await;

        let cookie = res.cookie(&store.name).unwrap();
        assert_eq!(cookie.secure(), Some(true));
    }

    #[tokio::test]
    async fn test_cookie_store_secure_policy_can_disable_https_secure() {
        let store = CookieStore::new()
            .key(Key::generate())
            .secure_cookie_policy(SecureCookiePolicy::Never);
        let mut req = TestClient::get("https://example.com/").build();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut flash = Flash::default();
        flash.success("saved");

        store
            .save_flash(&mut req, &mut depot, &mut res, flash)
            .await;

        let cookie = res.cookie(&store.name).unwrap();
        assert_eq!(cookie.secure(), Some(false));
    }

    #[tokio::test]
    async fn test_cookie_store_same_site_none_forces_secure() {
        let store = CookieStore::new()
            .key(Key::generate())
            .same_site(SameSite::None)
            .secure_cookie_policy(SecureCookiePolicy::Never);
        let mut req = TestClient::get("http://example.com/").build();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut flash = Flash::default();
        flash.success("saved");

        store
            .save_flash(&mut req, &mut depot, &mut res, flash)
            .await;

        let cookie = res.cookie(&store.name).unwrap();
        assert_eq!(cookie.same_site(), Some(SameSite::None));
        assert_eq!(cookie.secure(), Some(true));
    }

    #[tokio::test]
    async fn test_cookie_store_clear_same_site_none_uses_secure() {
        let store = CookieStore::new().same_site(SameSite::None);
        let mut req = TestClient::get("http://example.com/").build();
        let mut depot = Depot::new();
        let mut res = Response::new();

        store.clear_flash(&mut req, &mut depot, &mut res).await;

        let cookie = res.cookie(&store.name).unwrap();
        assert_eq!(cookie.max_age(), Some(Duration::seconds(0)));
        assert_eq!(cookie.same_site(), Some(SameSite::None));
        assert_eq!(cookie.secure(), Some(true));
    }

    #[tokio::test]
    async fn test_cookie_store_clear_infers_secure_from_https_scheme() {
        let store = CookieStore::new().name("__Secure-salvo.flash");
        let mut req = TestClient::get("https://example.com/").build();
        let mut depot = Depot::new();
        let mut res = Response::new();

        store.clear_flash(&mut req, &mut depot, &mut res).await;

        let cookie = res.cookie(&store.name).unwrap();
        assert_eq!(cookie.max_age(), Some(Duration::seconds(0)));
        assert_eq!(cookie.secure(), Some(true));
    }

    #[tokio::test]
    async fn test_cookie_store_clear_keeps_http_auto_policy_insecure() {
        let store = CookieStore::new();
        let mut req = TestClient::get("http://example.com/").build();
        let mut depot = Depot::new();
        let mut res = Response::new();

        store.clear_flash(&mut req, &mut depot, &mut res).await;

        let cookie = res.cookie(&store.name).unwrap();
        assert_eq!(cookie.max_age(), Some(Duration::seconds(0)));
        assert_eq!(cookie.secure(), Some(false));
    }

    #[tokio::test]
    async fn signed_flash_cannot_be_renamed_with_a_shared_key() {
        let key = Key::generate();
        let source = CookieStore::new().key(key.clone());
        let target = CookieStore::new().name("other").key(key);
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut flash = Flash::default();
        flash.success("saved");
        source
            .save_flash(&mut Request::new(), &mut depot, &mut res, flash)
            .await;
        let mut cookie = res.cookie(&source.name).unwrap().clone();
        cookie.set_name(target.name.clone());
        let mut req = Request::new();
        req.cookies_mut().add(cookie);
        assert!(target.load_flash(&mut req, &mut depot).await.is_none());
    }

    #[tokio::test]
    async fn test_cookie_store_rejects_unsigned_flash_cookie() {
        let store = CookieStore::new().key(Key::generate());
        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut flash = Flash::default();
        flash.success("forged");
        req.cookies_mut().add(Cookie::new(
            store.name.clone(),
            serde_json::to_string(&flash).unwrap(),
        ));

        assert!(store.load_flash(&mut req, &mut depot).await.is_none());
    }

    #[tokio::test]
    async fn duplicate_flash_cookies_prefer_first_valid_and_unshadow_forged_duplicates() {
        let key = Key::generate();
        let store = CookieStore::new().key(key);
        let mut depot = Depot::new();

        let make_signed_value = |msg: &'static str| {
            let mut flash = Flash::default();
            flash.info(msg);
            let value = store.encode_payload(&flash, store.compute_expires_at_unix());
            store
                .sign_cookie(Cookie::new(store.name.clone(), value))
                .value()
                .to_owned()
        };
        let first_valid = make_signed_value("first-specific");
        let second_valid = make_signed_value("second-parent");

        // When multiple valid signed cookies are sent, deterministic First-Wins order
        // selects the first verified candidate (RFC 6265 §5.4 serialization order;
        // per RFC 6265 §4.2.2 domain isolation still requires `__Host-` or distinct keys).
        let mut req = TestClient::get("https://app.example.com/dashboard")
            .add_header(
                "cookie",
                format!("salvo.flash={first_valid}; salvo.flash={second_valid}"),
                true,
            )
            .build();
        let loaded = store.load_flash(&mut req, &mut depot).await.unwrap();
        assert_eq!(loaded.0[0].value, "first-specific");

        // Trailing or leading forged duplicate cookies cannot shadow a valid signed flash cookie.
        for header in [
            format!("salvo.flash={first_valid}; salvo.flash=injected_parent"),
            format!("salvo.flash=forged_specific; salvo.flash={second_valid}"),
        ] {
            let mut req = TestClient::get("https://app.example.com/dashboard")
                .add_header("cookie", header, true)
                .build();
            let loaded = store.load_flash(&mut req, &mut depot).await;
            assert!(loaded.is_some());
        }
    }

    #[tokio::test]
    async fn expired_or_untimestamped_replayed_signed_cookies_are_rejected_server_side() {
        let key = Key::generate();
        let store = CookieStore::new().key(key);
        let mut depot = Depot::new();
        let mut flash = Flash::default();
        flash.warning("stale-replay");

        let past_exp = current_unix_timestamp() - 1;
        for expires_at in [Some(past_exp), None] {
            let signed = store.sign_cookie(Cookie::new(
                store.name.clone(),
                store.encode_payload(&flash, expires_at),
            ));
            let mut req = Request::new();
            req.cookies_mut().add(signed);
            assert!(
                store.load_flash(&mut req, &mut depot).await.is_none(),
                "expires_at={expires_at:?}"
            );
        }
    }

    #[tokio::test]
    async fn oversized_flash_cookie_emits_clear_cookie_instead_of_over_4kb_set_cookie() {
        let store = CookieStore::new().key(Key::generate());
        let mut req = TestClient::get("https://example.com/").build();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut flash = Flash::default();
        flash.error("x".repeat(MAX_FLASH_COOKIE_BYTES));

        store
            .save_flash(&mut req, &mut depot, &mut res, flash)
            .await;

        let cookie = res.cookie(&store.name).unwrap();
        assert_eq!(cookie.value(), "");
        assert_eq!(cookie.max_age(), Some(Duration::seconds(0)));
        assert_eq!(cookie.secure(), Some(true));
        assert!(cookie.encoded().to_string().len() <= MAX_FLASH_COOKIE_BYTES);
    }

    #[tokio::test]
    async fn percent_encoded_expansion_over_4kb_clears_cookie_in_flushed_set_cookie_header() {
        use salvo_core::http::header::SET_COOKIE;
        use salvo_core::prelude::*;

        use crate::FlashDepotExt;

        let key = Key::generate();
        let probe_store = CookieStore::new().key(key.clone());
        let msg = "中 ".repeat(750);
        let mut probe_flash = Flash::default();
        probe_flash.error(msg.clone());
        let probe_cookie = probe_store.sign_cookie(
            Cookie::build((
                probe_store.name.clone(),
                probe_store.encode_payload(&probe_flash, probe_store.compute_expires_at_unix()),
            ))
            .max_age(probe_store.max_age)
            .path(probe_store.cookie_path())
            .same_site(probe_store.same_site)
            .secure(true)
            .http_only(probe_store.http_only)
            .build(),
        );
        assert!(
            probe_cookie.to_string().len() < MAX_FLASH_COOKIE_BYTES,
            "unencoded length {} should be below 4096",
            probe_cookie.to_string().len()
        );
        assert!(
            probe_cookie.encoded().to_string().len() > MAX_FLASH_COOKIE_BYTES,
            "wire percent-encoded length {} should exceed 4096",
            probe_cookie.encoded().to_string().len()
        );

        #[handler]
        async fn write_expanding_flash(depot: &mut Depot) {
            depot.outgoing_flash_mut().error("中 ".repeat(750));
        }

        let service = Service::new(
            Router::new()
                .hoop(CookieStore::new().key(key).into_handler())
                .get(write_expanding_flash),
        );
        let res = TestClient::get("https://example.com/").send(&service).await;
        let set_cookies: Vec<&str> = res
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(set_cookies.len(), 1);
        assert!(set_cookies[0].starts_with("salvo.flash=;"));
        assert!(set_cookies[0].contains("Max-Age=0"));
        assert!(set_cookies[0].len() <= MAX_FLASH_COOKIE_BYTES);
    }

    #[tokio::test]
    async fn host_prefixed_and_with_key_share_verification_across_instances_and_force_secure() {
        use salvo_core::http::header::SET_COOKIE;
        use salvo_core::prelude::*;
        use salvo_core::test::{ResponseExt, TestClient};

        use crate::FlashDepotExt;

        #[handler]
        async fn set_msg(depot: &mut Depot) {
            depot.outgoing_flash_mut().info("saved");
        }
        #[handler]
        async fn read_msg(depot: &mut Depot, res: &mut Response) {
            let msg = depot
                .incoming_flash()
                .and_then(|f| f.first())
                .map(|m| m.value.clone())
                .unwrap_or_default();
            res.render(msg);
        }

        let shared_key = Key::generate();
        let writer_service = Service::new(
            Router::new()
                .hoop(CookieStore::host_prefixed(shared_key.clone()).into_handler())
                .get(set_msg),
        );
        let reader_service = Service::new(
            Router::new()
                .hoop(CookieStore::host_prefixed(shared_key).into_handler())
                .get(read_msg),
        );

        // Even over plain internal `http://` behind a TLS-offloading proxy, `host_prefixed`
        // emits `__Host-salvo.flash`, `Path=/`, and `Secure`.
        let set_res = TestClient::get("http://internal-upstream.local/")
            .send(&writer_service)
            .await;
        let raw_set_cookie = set_res.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
        assert!(raw_set_cookie.starts_with("__Host-salvo.flash="));
        assert!(raw_set_cookie.contains("Secure"));
        assert!(raw_set_cookie.contains("HttpOnly"));
        assert!(raw_set_cookie.contains("Path=/"));

        let cookie_pair = raw_set_cookie.split(';').next().unwrap();
        let mut get_res = TestClient::get("https://app.example.com/")
            .add_header(salvo_core::http::header::COOKIE, cookie_pair, true)
            .send(&reader_service)
            .await;
        assert_eq!(get_res.take_string().await.unwrap(), "saved");
    }
}
