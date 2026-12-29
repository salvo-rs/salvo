use std::borrow::Cow;

use salvo_core::async_trait;
use salvo_core::http::header::{AUTHORIZATION, HeaderName};
use salvo_core::http::{Method, Request};

use super::STANDARD_METHODS;

fn allows_method(allowed: Option<&[Method]>, method: &Method) -> bool {
    allowed.is_none_or(|methods| methods.contains(method))
}

/// Trait for extracting JWT tokens from HTTP requests.
///
/// Implementors of this trait provide different strategies for locating JWT tokens
/// in various parts of an HTTP request (headers, query string, cookies, etc.).
/// The `JwtAuth` middleware tries each configured finder in sequence until one
/// returns a token.
#[async_trait]
pub trait JwtTokenFinder: Send + Sync {
    /// Attempts to extract a JWT token from the request.
    ///
    /// Returns `Some(String)` containing the token if found, or `None` if no token
    /// could be extracted using this finder's strategy.
    async fn find_token(&self, req: &mut Request) -> Option<String>;
}

/// Extracts JWT tokens from HTTP request headers.
///
/// By default, this finder looks for Bearer tokens in the `Authorization`
/// header for all HTTP methods. Add `Proxy-Authorization` explicitly with
/// [`HeaderFinder::header_names`] if your deployment really uses it for origin
/// application authentication.
///
/// # Example
///
/// ```
/// use salvo::http::Method;
/// use salvo::jwt_auth::HeaderFinder;
///
/// // Default configuration
/// let finder = HeaderFinder::new();
///
/// // Custom configuration for specific methods
/// let get_only = HeaderFinder::new().allowed_methods(vec![Method::GET]);
/// ```
#[derive(Eq, PartialEq, Clone, Debug)]
#[non_exhaustive]
pub struct HeaderFinder {
    /// Methods for token extraction: `None` accepts all methods, including extensions.
    /// `Some(methods)` is an explicit allowlist; `Some(Vec::new())` disables extraction.
    pub allowed_methods: Option<Vec<Method>>,

    /// List of headers names to check for Bearer tokens.
    pub header_names: Vec<HeaderName>,
}
impl Default for HeaderFinder {
    fn default() -> Self {
        Self::new()
    }
}

impl HeaderFinder {
    /// Creates a new `HeaderFinder`.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            allowed_methods: None,
            header_names: vec![AUTHORIZATION],
        }
    }

    /// Get header names mutable reference.
    #[inline]
    pub fn header_names_mut(&mut self) -> &mut Vec<HeaderName> {
        &mut self.header_names
    }

    /// Sets header names and returns `Self`.
    #[inline]
    #[must_use]
    pub fn header_names(mut self, header_names: impl Into<Vec<HeaderName>>) -> Self {
        self.header_names = header_names.into();
        self
    }

    /// Returns an explicit method allowlist for mutation.
    ///
    /// If unrestricted, first restricts extraction to the standard HTTP methods.
    /// Clearing this list disables extraction. Set `allowed_methods` to `None`
    /// to accept all methods again.
    #[inline]
    pub fn allowed_methods_mut(&mut self) -> &mut Vec<Method> {
        self.allowed_methods
            .get_or_insert_with(|| STANDARD_METHODS.to_vec())
    }
    /// Restricts extraction to these methods. An empty list disables extraction.
    #[inline]
    #[must_use]
    pub fn allowed_methods(mut self, methods: Vec<Method>) -> Self {
        self.allowed_methods = Some(methods);
        self
    }
}
#[async_trait]
impl JwtTokenFinder for HeaderFinder {
    #[inline]
    async fn find_token(&self, req: &mut Request) -> Option<String> {
        if allows_method(self.allowed_methods.as_deref(), req.method()) {
            for header_name in &self.header_names {
                if let Some(Ok(auth)) = req.headers().get(header_name).map(|auth| auth.to_str())
                    && let Some((scheme, token)) = auth.split_once(' ')
                    && scheme.eq_ignore_ascii_case("Bearer")
                {
                    let token = token.trim_start();
                    if !token.is_empty() {
                        return Some(token.to_owned());
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::header::AUTHORIZATION;

    use super::*;

    #[tokio::test]
    async fn header_finder_rejects_prefixed_bearer_scheme() {
        let finder = HeaderFinder::new();
        let mut req = Request::new();
        req.headers_mut()
            .insert(AUTHORIZATION, "BearerX token".parse().unwrap());

        assert_eq!(finder.find_token(&mut req).await, None);
    }

    #[tokio::test]
    async fn header_finder_accepts_case_insensitive_bearer_scheme() {
        let finder = HeaderFinder::new();
        let mut req = Request::new();
        req.headers_mut()
            .insert(AUTHORIZATION, "bearer token".parse().unwrap());

        assert_eq!(finder.find_token(&mut req).await.as_deref(), Some("token"));
    }

    #[tokio::test]
    async fn cookie_finder_prefers_first_duplicate_and_skips_blank_shadow() {
        let finder = CookieFinder::new("token");

        let mut req = Request::new();
        req.headers_mut().insert(
            salvo_core::http::header::COOKIE,
            "token=valid_specific; token=injected_parent"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            finder.find_token(&mut req).await.as_deref(),
            Some("valid_specific")
        );

        let mut blank_shadow = Request::new();
        blank_shadow.headers_mut().insert(
            salvo_core::http::header::COOKIE,
            "token=; token=valid_token".parse().unwrap(),
        );
        assert_eq!(
            finder.find_token(&mut blank_shadow).await.as_deref(),
            Some("valid_token")
        );
    }
}

/// Extracts JWT tokens from request form data.
///
/// Searches URL-encoded forms. For file uploads, prefer a header or opt in with
/// [`Self::allow_multipart`].
///
/// # Example
///
/// ```
/// use salvo::http::Method;
/// use salvo::jwt_auth::FormFinder;
///
/// // Create finder that looks for a form field named "access_token"
/// let finder = FormFinder::new("access_token");
///
/// // Limit to POST requests only
/// let post_only = FormFinder::new("access_token").allowed_methods(vec![Method::POST]);
/// ```
#[derive(Eq, PartialEq, Clone, Default, Debug)]
#[non_exhaustive]
pub struct FormFinder {
    allow_multipart: bool,
    /// Methods for token extraction: `None` accepts all methods, including extensions.
    /// `Some(methods)` is an explicit allowlist; `Some(Vec::new())` disables extraction.
    pub allowed_methods: Option<Vec<Method>>,

    /// Name of the form field containing the token.
    pub field_name: Cow<'static, str>,
}
impl FormFinder {
    /// Creates a new `FormFinder`.
    #[inline]
    pub fn new<T: Into<Cow<'static, str>>>(field_name: T) -> Self {
        Self {
            allow_multipart: false,
            field_name: field_name.into(),
            allowed_methods: None,
        }
    }
    /// Returns an explicit method allowlist for mutation.
    ///
    /// If unrestricted, first restricts extraction to the standard HTTP methods.
    /// Clearing this list disables extraction. Set `allowed_methods` to `None`
    /// to accept all methods again.
    #[inline]
    pub fn allowed_methods_mut(&mut self) -> &mut Vec<Method> {
        self.allowed_methods
            .get_or_insert_with(|| STANDARD_METHODS.to_vec())
    }
    /// Restricts extraction to these methods. An empty list disables extraction.
    #[inline]
    #[must_use]
    pub fn allowed_methods(mut self, methods: Vec<Method>) -> Self {
        self.allowed_methods = Some(methods);
        self
    }

    /// Allow multipart parsing, including temporary file creation, before
    /// token verification. Apply appropriate upload limits before enabling it.
    #[must_use]
    pub fn allow_multipart(mut self, allow: bool) -> Self {
        self.allow_multipart = allow;
        self
    }
}
#[async_trait]
impl JwtTokenFinder for FormFinder {
    #[inline]
    async fn find_token(&self, req: &mut Request) -> Option<String> {
        if !self.allow_multipart
            && req
                .content_type()
                .is_some_and(|mime| mime.type_().as_str() == "multipart")
        {
            return None;
        }
        if allows_method(self.allowed_methods.as_deref(), req.method()) {
            non_blank(req.form(&self.field_name).await)
        } else {
            None
        }
    }
}

/// A blank value is not a token. Returning it would stop `JwtAuth` from asking
/// the finders after this one, as [`HeaderFinder`] already avoids for an empty
/// `Bearer` credential.
fn non_blank(token: Option<String>) -> Option<String> {
    token.filter(|token| !token.trim().is_empty())
}

/// Extracts JWT tokens from URL query parameters.
///
/// This finder looks for a token in the request's query string using a specified parameter name.
///
/// # Example
///
/// ```
/// use salvo::http::Method;
/// use salvo::jwt_auth::QueryFinder;
///
/// // Create finder that looks for query parameter "token"
/// let finder = QueryFinder::new("token");
///
/// // Limit to GET requests only
/// let get_only = QueryFinder::new("token").allowed_methods(vec![Method::GET]);
/// ```
#[derive(Eq, PartialEq, Clone, Default, Debug)]
#[non_exhaustive]
pub struct QueryFinder {
    /// Methods for token extraction: `None` accepts all methods, including extensions.
    /// `Some(methods)` is an explicit allowlist; `Some(Vec::new())` disables extraction.
    pub allowed_methods: Option<Vec<Method>>,

    /// Name of the query parameter containing the token.
    pub query_name: Cow<'static, str>,
}
impl QueryFinder {
    /// Creates a new `QueryFinder`.
    #[inline]
    pub fn new<T: Into<Cow<'static, str>>>(query_name: T) -> Self {
        Self {
            query_name: query_name.into(),
            allowed_methods: None,
        }
    }
    /// Returns an explicit method allowlist for mutation.
    ///
    /// If unrestricted, first restricts extraction to the standard HTTP methods.
    /// Clearing this list disables extraction. Set `allowed_methods` to `None`
    /// to accept all methods again.
    #[inline]
    pub fn allowed_methods_mut(&mut self) -> &mut Vec<Method> {
        self.allowed_methods
            .get_or_insert_with(|| STANDARD_METHODS.to_vec())
    }
    /// Restricts extraction to these methods. An empty list disables extraction.
    #[inline]
    #[must_use]
    pub fn allowed_methods(mut self, methods: Vec<Method>) -> Self {
        self.allowed_methods = Some(methods);
        self
    }
}

#[async_trait]
impl JwtTokenFinder for QueryFinder {
    #[inline]
    async fn find_token(&self, req: &mut Request) -> Option<String> {
        if allows_method(self.allowed_methods.as_deref(), req.method()) {
            non_blank(req.query(&self.query_name))
        } else {
            None
        }
    }
}

/// Extracts JWT tokens from cookies.
///
/// This finder looks for a token in the request's cookies using a specified cookie name.
///
/// # Example
///
/// ```
/// use salvo::http::Method;
/// use salvo::jwt_auth::CookieFinder;
///
/// // Create finder that looks for cookie named "jwt"
/// let finder = CookieFinder::new("jwt");
///
/// // Limit to specific methods
/// let restricted = CookieFinder::new("jwt").allowed_methods(vec![Method::GET, Method::POST]);
/// ```
#[derive(Eq, PartialEq, Clone, Default, Debug)]
#[non_exhaustive]
pub struct CookieFinder {
    /// Methods for token extraction: `None` accepts all methods, including extensions.
    /// `Some(methods)` is an explicit allowlist; `Some(Vec::new())` disables extraction.
    pub allowed_methods: Option<Vec<Method>>,

    /// Name of the cookie containing the token.
    pub cookie_name: Cow<'static, str>,
}
impl CookieFinder {
    /// Creates a new `CookieFinder`.
    #[inline]
    pub fn new<T: Into<Cow<'static, str>>>(cookie_name: T) -> Self {
        Self {
            cookie_name: cookie_name.into(),
            allowed_methods: None,
        }
    }
    /// Returns an explicit method allowlist for mutation.
    ///
    /// If unrestricted, first restricts extraction to the standard HTTP methods.
    /// Clearing this list disables extraction. Set `allowed_methods` to `None`
    /// to accept all methods again.
    #[inline]
    pub fn allowed_methods_mut(&mut self) -> &mut Vec<Method> {
        self.allowed_methods
            .get_or_insert_with(|| STANDARD_METHODS.to_vec())
    }
    /// Restricts extraction to these methods. An empty list disables extraction.
    #[inline]
    #[must_use]
    pub fn allowed_methods(mut self, methods: Vec<Method>) -> Self {
        self.allowed_methods = Some(methods);
        self
    }
}
#[async_trait]
impl JwtTokenFinder for CookieFinder {
    #[inline]
    async fn find_token(&self, req: &mut Request) -> Option<String> {
        if !allows_method(self.allowed_methods.as_deref(), req.method()) {
            return None;
        }
        let has_delta = req
            .cookies()
            .delta()
            .any(|cookie| cookie.name() == self.cookie_name);
        if has_delta || !req.headers().contains_key(salvo_core::http::header::COOKIE) {
            return non_blank(req.cookie(&self.cookie_name).map(|c| c.value().to_owned()));
        }

        // Follow Salvo's deterministic First-Wins `CookieJar` policy while skipping
        // blank leading duplicates (and honoring upstream `CookieJar` mutations).
        // Per RFC 6265 §4.2.2, servers should not rely on RFC 6265 §5.4 serialization
        // order alone for security isolation; use `__Host-` cookie prefixes or
        // distinct cookie names/signing keys across security boundaries.
        let mut first_header_value: Option<String> = None;
        let mut first_non_blank: Option<String> = None;
        for header in req.headers().get_all(salvo_core::http::header::COOKIE) {
            let Ok(header) = header.to_str() else {
                continue;
            };
            for pair in header.split(';').map(str::trim) {
                let Ok(cookie) = salvo_core::http::cookie::Cookie::parse(pair) else {
                    continue;
                };
                if cookie.name() != self.cookie_name {
                    continue;
                }
                let decoded = if cookie.value().contains('%') {
                    let Ok(decoded) = percent_decode_utf8(cookie.value()) else {
                        continue;
                    };
                    decoded
                } else {
                    cookie.value().to_owned()
                };
                if first_header_value.is_none() {
                    first_header_value = Some(decoded.clone());
                }
                if first_non_blank.is_none() && !decoded.trim().is_empty() {
                    first_non_blank = Some(decoded);
                }
            }
        }

        let jar_value = req.cookie(&self.cookie_name).map(|c| c.value());
        if jar_value != first_header_value.as_deref() {
            return non_blank(jar_value.map(str::to_owned));
        }
        first_non_blank
    }
}

fn percent_decode_utf8(value: &str) -> Result<String, std::string::FromUtf8Error> {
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
    String::from_utf8(out)
}
