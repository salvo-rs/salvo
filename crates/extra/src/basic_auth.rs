//! Middleware for HTTP Basic Authentication.
//!
//! This middleware implements the standard HTTP Basic Authentication scheme as described in RFC 7617.
//! It extracts credentials from the Authorization header and validates them against your custom validator.
//!
//! # Example
//!
//! For static credentials, prefer [`StaticBasicAuthValidator`], which hashes and
//! compares usernames and passwords in constant time without leaking credential
//! lengths or short-circuiting:
//!
//! ```no_run
//! use salvo_core::prelude::*;
//! use salvo_extra::basic_auth::{BasicAuth, StaticBasicAuthValidator};
//!
//! #[handler]
//! async fn hello() -> &'static str {
//!     "Hello"
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let validator = StaticBasicAuthValidator::new("root", "pwd");
//!     let auth_handler = BasicAuth::new(validator);
//!     let router = Router::with_hoop(auth_handler).goal(hello);
//!
//!     let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
//!     Server::new(acceptor).serve(router).await;
//! }
//! ```
use std::fmt::{self, Debug, Formatter};

use base64::engine::{Engine, general_purpose};
use salvo_core::http::header::{AUTHORIZATION, HeaderName, HeaderValue};
use salvo_core::http::{Request, Response, StatusCode};
use salvo_core::{Depot, Error, FlowCtrl, Handler, async_trait};

/// key used when insert into depot.
pub const USERNAME_KEY: &str = "::salvo::basic_auth::username";

/// Validator for Basic Authentication credentials.
pub trait BasicAuthValidator: Send + Sync {
    /// Validates whether the provided username and password are correct.
    ///
    /// Implement this method to check credentials against your authentication system.
    /// Return `true` if authentication succeeds, `false` otherwise.
    fn validate(
        &self,
        username: &str,
        password: &str,
        depot: &mut Depot,
    ) -> impl Future<Output = bool> + Send;
}

/// Extension trait for retrieving the authenticated username from a Depot.
pub trait BasicAuthDepotExt {
    /// Returns the authenticated username if authentication was successful.
    fn basic_auth_username(&self) -> Option<&str>;
}

impl BasicAuthDepotExt for Depot {
    fn basic_auth_username(&self) -> Option<&str> {
        self.get::<String>(USERNAME_KEY).map(|v| &**v).ok()
    }
}

#[derive(Clone, Copy)]
struct HashedCredential {
    username_hash: [u8; 32],
    password_hash: [u8; 32],
}

/// Constant-time validator for one or more static `(username, password)` pairs.
///
/// Both expected and candidate usernames and passwords are hashed to fixed
/// 32-byte SHA-256 digests and compared using a branchless bitwise XOR fold across
/// every configured entry without early return. This avoids leaking username or
/// password lengths, user existence, or position in the credential list via timing
/// differences, and avoids retaining plaintext credentials in memory.
///
/// # Example
///
/// ```
/// use salvo_extra::basic_auth::{BasicAuth, StaticBasicAuthValidator};
///
/// let validator = StaticBasicAuthValidator::new("admin", "s3cr3t")
///     .with_credential("metrics", "m3tr1cs-pwd");
/// let _auth = BasicAuth::new(validator);
/// ```
#[derive(Clone, Default)]
pub struct StaticBasicAuthValidator {
    entries: Vec<HashedCredential>,
}

impl Debug for StaticBasicAuthValidator {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticBasicAuthValidator")
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl StaticBasicAuthValidator {
    /// Creates a validator with a single `(username, password)` pair.
    #[inline]
    #[must_use]
    pub fn new(username: impl AsRef<str>, password: impl AsRef<str>) -> Self {
        Self::empty().with_credential(username, password)
    }

    /// Creates an empty validator that rejects all credentials until entries are added.
    #[inline]
    #[must_use]
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Creates a validator from an iterator of `(username, password)` pairs.
    #[must_use]
    pub fn from_pairs<I, U, P>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (U, P)>,
        U: AsRef<str>,
        P: AsRef<str>,
    {
        let entries = pairs
            .into_iter()
            .map(|(u, p)| HashedCredential {
                username_hash: sha256(u.as_ref().as_bytes()),
                password_hash: sha256(p.as_ref().as_bytes()),
            })
            .collect();
        Self { entries }
    }

    /// Appends another valid `(username, password)` pair to this validator.
    #[inline]
    #[must_use]
    pub fn with_credential(mut self, username: impl AsRef<str>, password: impl AsRef<str>) -> Self {
        self.entries.push(HashedCredential {
            username_hash: sha256(username.as_ref().as_bytes()),
            password_hash: sha256(password.as_ref().as_bytes()),
        });
        self
    }

    /// Returns the number of configured credential pairs.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no credential pairs are configured.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Evaluates `(username, password)` in constant time across all configured entries.
    #[must_use]
    pub fn verify(&self, username: &str, password: &str) -> bool {
        let user_hash = sha256(username.as_bytes());
        let pass_hash = sha256(password.as_bytes());
        let mut matched = 0u8;
        for entry in &self.entries {
            let user_ok = ct_eq_32(&entry.username_hash, &user_hash);
            let pass_ok = ct_eq_32(&entry.password_hash, &pass_hash);
            matched |= std::hint::black_box(user_ok & pass_ok);
        }
        std::hint::black_box(matched) == 1
    }
}

impl BasicAuthValidator for StaticBasicAuthValidator {
    async fn validate(&self, username: &str, password: &str, _depot: &mut Depot) -> bool {
        self.verify(username, password)
    }
}

#[inline(never)]
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> u8 {
    let mut diff = 0u8;
    let mut i = 0;
    while i < 32 {
        diff |= std::hint::black_box(a[i] ^ b[i]);
        i += 1;
    }
    let is_zero = ((u16::from(std::hint::black_box(diff)).wrapping_sub(1)) >> 8) as u8;
    std::hint::black_box(is_zero & 1)
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
    0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
    0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
    0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
    0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
    0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
    0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let (blocks, rem) = data.as_chunks::<64>();
    for block in blocks {
        sha256_compress(&mut state, block);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 64];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;

    if rem.len() >= 56 {
        sha256_compress(&mut state, &tail);
        tail = [0u8; 64];
    }
    tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
    sha256_compress(&mut state, &tail);

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// HTTP Basic authentication using the `Authorization` header by default.
///
/// Proxy credentials belong to a separate authentication scope. Applications
/// that deliberately use `Proxy-Authorization` for origin authentication must
/// opt in with [`BasicAuth::set_header_names`].
pub struct BasicAuth<V: BasicAuthValidator> {
    realm: String,
    header_names: Vec<HeaderName>,
    validator: V,
}

impl<V: BasicAuthValidator> Debug for BasicAuth<V> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("BasicAuth")
            .field("realm", &self.realm)
            .field("header_names", &self.header_names)
            .finish()
    }
}

impl<V> BasicAuth<V>
where
    V: BasicAuthValidator,
{
    /// Creates a new `BasicAuthValidator`.
    #[inline]
    pub fn new(validator: V) -> Self {
        Self {
            realm: "realm".to_owned(),
            header_names: vec![AUTHORIZATION],
            validator,
        }
    }

    /// Set the realm for the Basic Authentication.
    #[inline]
    #[must_use]
    pub fn set_realm(mut self, realm: impl Into<String>) -> Self {
        self.realm = realm.into();
        self
    }

    /// Get the realm of the Basic Authentication.
    #[inline]
    pub fn realm(&self) -> &str {
        &self.realm
    }

    /// Set the header names for the Basic Authentication.
    #[inline]
    #[must_use]
    pub fn set_header_names(mut self, header_names: impl Into<Vec<HeaderName>>) -> Self {
        self.header_names = header_names.into();
        self
    }

    /// Get the header names of the Basic Authentication.
    #[inline]
    pub fn header_names(&self) -> &Vec<HeaderName> {
        &self.header_names
    }

    /// Returns a mutable reference to the header names.
    #[inline]
    pub fn header_names_mut(&mut self) -> &mut Vec<HeaderName> {
        &mut self.header_names
    }

    /// Ask for credentials by setting the `WWW-Authenticate` header.
    #[inline]
    pub fn ask_credentials(&self, res: &mut Response) {
        ask_credentials(res, &self.realm)
    }

    /// Parse credentials from the request.
    #[inline]
    pub fn parse_credentials(&self, req: &Request) -> Result<(String, String), Error> {
        parse_credentials(req, &self.header_names)
    }
}

#[doc(hidden)]
#[inline]
pub fn ask_credentials(res: &mut Response, realm: impl AsRef<str>) {
    // `{:?}` already escapes CR/LF, but a realm carrying other bytes that
    // are not legal `HeaderValue` characters (anything outside visible ASCII)
    // would still cause the parse to fail. Fall back to a bare challenge in
    // that case so the request resolves with a 401 instead of panicking the
    // request task.
    let challenge = format!("Basic realm={:?}", realm.as_ref());
    let value =
        HeaderValue::try_from(challenge).unwrap_or_else(|_| HeaderValue::from_static("Basic"));
    res.headers_mut().insert("WWW-Authenticate", value);
    res.status_code(StatusCode::UNAUTHORIZED);
}

#[doc(hidden)]
pub fn parse_credentials(
    req: &Request,
    header_names: &[HeaderName],
) -> Result<(String, String), Error> {
    // Try every configured header for Basic credentials. A non-Basic (or empty)
    // value on one header must not shadow valid Basic credentials on a later one,
    // e.g. `Authorization: Bearer ..` alongside `Proxy-Authorization: Basic ..`.
    for header_name in header_names {
        if let Some(header_value) = req.headers().get(header_name) {
            let authorization = header_value.to_str().unwrap_or_default();
            if let Some(credentials) = parse_basic_authorization(authorization)? {
                return Ok(credentials);
            }
        }
    }
    Err(Error::other("parse http header failed"))
}

/// Parses a single `Authorization`-style header value as Basic credentials.
///
/// Returns `Ok(None)` when the value is not a Basic challenge (so the caller can
/// try the next header), `Ok(Some(..))` on success, and `Err(..)` when the value
/// is a Basic challenge but malformed.
fn parse_basic_authorization(authorization: &str) -> Result<Option<(String, String)>, Error> {
    let Some((scheme, auth)) = authorization.split_once(' ') else {
        return Ok(None);
    };
    if !scheme.eq_ignore_ascii_case("Basic") {
        return Ok(None);
    }
    let auth = auth.trim_start();
    if auth.is_empty() {
        return Err(Error::other("`authorization` has bad format"));
    }
    let auth_bytes = general_purpose::STANDARD
        .decode(auth)
        .map_err(Error::other)?;
    let auth = String::from_utf8(auth_bytes)
        .map_err(|_| Error::other("credentials contain invalid UTF-8"))?;
    if let Some((username, password)) = auth.split_once(':') {
        Ok(Some((username.to_owned(), password.to_owned())))
    } else {
        Err(Error::other("`authorization` has bad format"))
    }
}

#[async_trait]
impl<V> Handler for BasicAuth<V>
where
    V: BasicAuthValidator + 'static,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        if let Ok((username, password)) = self.parse_credentials(req)
            && self.validator.validate(&username, &password, depot).await
        {
            depot.insert(USERNAME_KEY, username);
            ctrl.call_next(req, depot, res).await;
            return;
        }
        self.ask_credentials(res);
        ctrl.skip_rest();
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::header::PROXY_AUTHORIZATION;
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};

    use super::*;

    #[handler]
    async fn hello() -> &'static str {
        "Hello"
    }

    struct Validator;
    impl BasicAuthValidator for Validator {
        async fn validate(&self, username: &str, password: &str, _depot: &mut Depot) -> bool {
            username == "root" && password == "pwd"
        }
    }

    #[tokio::test]
    async fn test_basic_auth() {
        let auth_handler = BasicAuth::new(Validator);
        let router = Router::with_hoop(auth_handler).goal(hello);
        let service = Service::new(router);

        let content = TestClient::get("http://127.0.0.1:8698/")
            .basic_auth("root", Some("pwd"))
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Hello"));

        let content = TestClient::get("http://127.0.0.1:8698/")
            .basic_auth("root", Some("pwd2"))
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Unauthorized"));
    }

    #[test]
    fn test_parse_credentials_utf8() {
        // Test valid UTF-8 credentials
        let mut req = Request::new();
        req.headers_mut().insert(
            AUTHORIZATION,
            "Basic cm9vdDpwd2Q=".parse().unwrap(), // root:pwd
        );
        let result = parse_credentials(&req, &[AUTHORIZATION]);
        assert!(result.is_ok());
        let (username, password) = result.unwrap();
        assert_eq!(username, "root");
        assert_eq!(password, "pwd");
    }

    #[test]
    fn test_parse_credentials_invalid_utf8() {
        // Test invalid UTF-8 sequence - 0xFF is not valid UTF-8
        let mut req = Request::new();
        req.headers_mut().insert(
            AUTHORIZATION,
            "Basic //86cHdk".parse().unwrap(), // Contains invalid UTF-8
        );
        let result = parse_credentials(&req, &[AUTHORIZATION]);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_credentials_unicode() {
        // Test valid Unicode credentials (Chinese characters)
        let mut req = Request::new();
        req.headers_mut().insert(
            AUTHORIZATION,
            "Basic 55So5oi3OuWvhueggQ==".parse().unwrap(), // 用户:密码 (user:password in Chinese)
        );
        let result = parse_credentials(&req, &[AUTHORIZATION]);
        assert!(result.is_ok());
        let (username, password) = result.unwrap();
        assert_eq!(username, "用户");
        assert_eq!(password, "密码");
    }

    #[test]
    fn test_parse_credentials_falls_through_non_basic_header() {
        // A non-Basic value on the first header must not shadow valid Basic
        // credentials on a later one.
        let mut req = Request::new();
        req.headers_mut()
            .insert(AUTHORIZATION, "Bearer sometoken".parse().unwrap());
        req.headers_mut()
            .insert(PROXY_AUTHORIZATION, "Basic cm9vdDpwd2Q=".parse().unwrap());

        let result = parse_credentials(&req, &[AUTHORIZATION, PROXY_AUTHORIZATION]);
        assert!(result.is_ok());
        let (username, password) = result.unwrap();
        assert_eq!(username, "root");
        assert_eq!(password, "pwd");
    }

    #[test]
    fn test_parse_credentials_rejects_prefixed_scheme() {
        let mut req = Request::new();
        req.headers_mut()
            .insert(AUTHORIZATION, "BasicX cm9vdDpwd2Q=".parse().unwrap());

        assert!(parse_credentials(&req, &[AUTHORIZATION]).is_err());
    }

    #[test]
    fn test_parse_credentials_accepts_case_insensitive_scheme() {
        let mut req = Request::new();
        req.headers_mut()
            .insert(AUTHORIZATION, "basic cm9vdDpwd2Q=".parse().unwrap());

        assert_eq!(
            parse_credentials(&req, &[AUTHORIZATION]).unwrap(),
            ("root".to_owned(), "pwd".to_owned())
        );
    }

    #[test]
    fn test_sha256_nist_vectors() {
        fn to_hex(bytes: &[u8; 32]) -> String {
            let mut s = String::with_capacity(64);
            for b in bytes {
                use std::fmt::Write as _;
                let _ = write!(s, "{b:02x}");
            }
            s
        }

        assert_eq!(
            to_hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56-byte two-block padding boundary
        assert_eq!(
            to_hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 112-byte multi-block vector
        assert_eq!(
            to_hex(&sha256(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            )),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
    }

    #[tokio::test]
    async fn test_static_basic_auth_validator() {
        let empty = StaticBasicAuthValidator::empty();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert!(!empty.verify("", ""));
        assert!(!empty.verify("root", "pwd"));

        let validator = StaticBasicAuthValidator::from_pairs([
            ("alice", "correct-horse-battery-staple"),
            ("用户", "密码"),
        ])
        .with_credential("ops", "");
        assert_eq!(validator.len(), 3);
        assert!(!validator.is_empty());
        // Debug output must not expose secret hashes or plaintexts.
        let dbg_str = format!("{validator:?}");
        assert!(dbg_str.contains("StaticBasicAuthValidator"));
        assert!(!dbg_str.contains("correct-horse"));

        assert!(validator.verify("alice", "correct-horse-battery-staple"));
        assert!(validator.verify("用户", "密码"));
        assert!(validator.verify("ops", ""));
        // Swapped credentials or cross-entry username/password pairs must fail.
        assert!(!validator.verify("alice", "密码"));
        assert!(!validator.verify("用户", "correct-horse-battery-staple"));
        assert!(!validator.verify("alice", "correct-horse-battery-stapl"));
        assert!(!validator.verify("alic", "correct-horse-battery-staple"));

        let router = Router::with_hoop(BasicAuth::new(validator)).goal(hello);
        let service = Service::new(router);

        let ok_res = TestClient::get("http://127.0.0.1:8698/")
            .basic_auth("alice", Some("correct-horse-battery-staple"))
            .send(&service)
            .await;
        assert_eq!(ok_res.status_code, Some(StatusCode::OK));

        let fail_res = TestClient::get("http://127.0.0.1:8698/")
            .basic_auth("alice", Some("wrong"))
            .send(&service)
            .await;
        assert_eq!(fail_res.status_code, Some(StatusCode::UNAUTHORIZED));
    }
}
