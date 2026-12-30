mod base;
mod delete;
mod get;
mod head;
mod options;
mod patch;
mod post;

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

use base64::Engine;
pub(crate) use delete::delete_handler;
pub(crate) use get::get_handler;
pub(crate) use head::head_handler;
pub(crate) use options::options_handler;
pub(crate) use patch::patch_handler;
pub(crate) use post::post_handler;
use salvo_core::http::{HeaderMap, HeaderValue};
use salvo_core::{Request, Response};

use crate::error::{ProtocolError, TusError};
use crate::options::TusOptions;
use crate::stores::{DataStore, Extension, UploadInfo};
use crate::{H_TUS_RESUMABLE, TUS_VERSION};

pub(crate) const EXPOSE_HEADERS: &str = "Location, Upload-Offset, Upload-Length, Upload-Metadata, Upload-Expires, Tus-Resumable, Tus-Version, Tus-Extension, Tus-Max-Size, Tus-Checksum-Algorithm";
pub(crate) const DEFAULT_ALLOW_HEADERS: &str = "Tus-Resumable, Upload-Length, Upload-Defer-Length, Upload-Offset, Upload-Metadata, Upload-Concat, Upload-Checksum, Content-Type, Content-Length, X-HTTP-Method-Override";
const MAX_UPLOAD_METADATA_HEADER_LEN: usize = 64 * 1024;
const MAX_UPLOAD_METADATA_ENTRIES: usize = 128;

// Upload expiration applies to unfinished uploads. Retention of completed
// resources is a separate storage policy, not an upload timeout.
pub(crate) fn upload_expiration(
    store: &dyn DataStore,
    info: &UploadInfo,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if !store.has_extension(Extension::Expiration)
        || matches!((info.size, info.offset), (Some(size), Some(offset)) if size == offset)
    {
        return None;
    }
    let expiration = store.get_expiration()?;
    if expiration.is_zero() {
        return None;
    }
    let created = chrono::DateTime::parse_from_rfc3339(&info.creation_date).ok()?;
    let delta = chrono::Duration::from_std(expiration).ok()?;
    created
        .with_timezone(&chrono::Utc)
        .checked_add_signed(delta)
}

pub(crate) async fn finish_upload(
    req: &Request,
    res: &mut Response,
    opts: &TusOptions,
    upload: UploadInfo,
) -> Result<(), TusError> {
    let Some(hook) = &opts.on_upload_finish else {
        return Ok(());
    };
    let patch = hook(req, upload).await?;
    if let Some(status) = patch.status_code {
        res.status_code = Some(status);
    } else if patch.body.is_some()
        && res.status_code == Some(salvo_core::http::StatusCode::NO_CONTENT)
    {
        res.status_code = Some(salvo_core::http::StatusCode::OK);
    }
    if let Some(body) = patch.body {
        res.write_body(body)
            .map_err(|_| TusError::Internal("failed to write response body".into()))?;
    }
    if let Some(headers) = patch.headers {
        for name in headers.keys() {
            if !res.headers.contains_key(name) {
                for value in headers.get_all(name) {
                    res.headers.append(name, value.clone());
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn apply_common_headers<'a>(
    req: &Request,
    opts: &TusOptions,
    headers: &'a mut HeaderMap,
) -> &'a mut HeaderMap {
    headers.insert(H_TUS_RESUMABLE, HeaderValue::from_static(TUS_VERSION));
    apply_cors_headers(req, opts, headers);
    headers.insert("cache-control", HeaderValue::from_static("no-store"));

    headers
}

pub(crate) fn apply_options_headers<'a>(
    req: &Request,
    opts: &TusOptions,
    headers: &'a mut HeaderMap,
) -> &'a mut HeaderMap {
    apply_cors_headers(req, opts, headers);
    headers.insert("cache-control", HeaderValue::from_static("no-store"));

    headers
}

fn apply_cors_headers(req: &Request, opts: &TusOptions, headers: &mut HeaderMap) {
    if let Some(origin) = cors_allow_origin(req, opts) {
        // `*` must never be paired with credentials. The wildcard is only used
        // when no explicit allowlist matched, in which case credentials are not
        // honored regardless of `allowed_credentials`.
        let is_wildcard = origin.as_bytes() == b"*";
        headers.insert("access-control-allow-origin", origin);
        if opts.allowed_credentials && !is_wildcard {
            headers.insert(
                "access-control-allow-credentials",
                HeaderValue::from_static("true"),
            );
        }
    }
    if opts.allowed_credentials || !opts.allowed_origins.is_empty() {
        salvo_core::http::append_vary_header(headers, "Origin");
    }
    insert_joined_header(
        headers,
        "access-control-expose-headers",
        EXPOSE_HEADERS,
        &opts.exposed_headers,
    );
}

fn cors_allow_origin(req: &Request, opts: &TusOptions) -> Option<HeaderValue> {
    let origin = req
        .headers()
        .get("origin")
        .and_then(|value| value.to_str().ok());

    // An explicitly listed origin always wins, so a trusted origin keeps getting
    // its exact value reflected (and credentials, in `apply_cors_headers`) even
    // when the allowlist also contains `*`.
    if let Some(origin) = origin
        && opts.allowed_origins.iter().any(|allowed| allowed == origin)
    {
        return HeaderValue::from_str(origin).ok();
    }

    // Otherwise, an empty or wildcard allowlist never reflects an arbitrary
    // `Origin`. Reflecting the request origin together with
    // `Access-Control-Allow-Credentials: true` would let any site read responses
    // using the victim's cookies, so fall back to `*` (which the browser rejects
    // in combination with credentials) instead of reflecting.
    if opts.allowed_origins.is_empty() || opts.allowed_origins.iter().any(|allowed| allowed == "*")
    {
        return Some(HeaderValue::from_static("*"));
    }

    None
}

pub(crate) fn insert_joined_header(
    headers: &mut HeaderMap,
    name: &'static str,
    default_values: &str,
    extra_values: &[String],
) {
    if extra_values.is_empty() {
        if let Ok(v) = HeaderValue::from_str(default_values) {
            headers.insert(name, v);
        }
        return;
    }

    let value = format!("{default_values}, {}", extra_values.join(", "));
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.insert(name, value);
    }
}

/// Parsed tus `Upload-Metadata` values.
///
/// Values are decoded bytes. `None` represents a key with no value, while
/// `Some(Vec::new())` represents an explicitly empty value. Use
/// [`Metadata::get_text`] when a field is expected to contain UTF-8 text.
#[derive(Clone, Debug, Default)]
pub struct Metadata(
    /// Parsed `Upload-Metadata` values keyed by metadata name.
    pub HashMap<String, Option<Vec<u8>>>,
);

impl Metadata {
    /// Borrows a metadata value as UTF-8 text without replacing invalid bytes.
    ///
    /// Returns `Ok(None)` for a missing key or a key without a value, and
    /// `Ok(Some(""))` for an explicitly empty value.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not valid UTF-8. The raw bytes remain
    /// available through the underlying map.
    ///
    /// ```
    /// use salvo_tus::Metadata;
    ///
    /// let metadata = Metadata::parse_metadata("name 5paH5Lu2,binary /w==").unwrap();
    /// assert_eq!(metadata.get_text("name").unwrap(), Some("文件"));
    /// assert!(metadata.get_text("binary").is_err());
    /// ```
    pub fn get_text(&self, key: &str) -> Result<Option<&str>, std::str::Utf8Error> {
        self.get(key)
            .and_then(Option::as_deref)
            .map(std::str::from_utf8)
            .transpose()
    }

    /// Parses a tus `Upload-Metadata` header value.
    pub fn parse_metadata(raw: &str) -> Result<Self, ProtocolError> {
        if raw.len() > MAX_UPLOAD_METADATA_HEADER_LEN || raw.trim().is_empty() {
            return Err(ProtocolError::InvalidMetadata);
        }

        let mut map = HashMap::new();

        for (index, item) in raw.split(',').enumerate() {
            if index >= MAX_UPLOAD_METADATA_ENTRIES {
                return Err(ProtocolError::InvalidMetadata);
            }
            // Accept the separator spaces emitted by `stringify`, preserving
            // a trailing space that denotes an explicitly empty value.
            let item = if index == 0 {
                item
            } else {
                item.trim_start_matches(' ')
            };

            let (key, raw_value) = match item.split_once(' ') {
                Some((key, rest)) => {
                    if rest.contains(' ') {
                        return Err(ProtocolError::InvalidMetadata);
                    }
                    (key, Some(rest))
                }
                None => (item, None),
            };

            if !validate_key(key) || map.contains_key(key) {
                return Err(ProtocolError::InvalidMetadata);
            }

            let decoded = match raw_value {
                Some(value) => Some(
                    base64::engine::general_purpose::STANDARD
                        .decode(value)
                        .map_err(|_| ProtocolError::InvalidMetadata)?,
                ),
                None => None,
            };
            map.insert(key.to_owned(), decoded);
        }

        Ok(Self(map))
    }

    /// Serializes metadata into a tus `Upload-Metadata` header value.
    #[must_use]
    pub fn stringify(metadata: Self) -> String {
        metadata
            .0
            .iter()
            .map(|(key, value)| match value {
                Some(value) => {
                    let encoded = base64::engine::general_purpose::STANDARD.encode(value);
                    format!("{key} {encoded}")
                }
                None => key.to_owned(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn validate_key(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    // The TUS spec requires Upload-Metadata keys to consist of ASCII characters,
    // excluding spaces and commas. We additionally require visible ASCII so the
    // value can be safely placed back into a response header without panics or
    // header-injection (CR/LF/NUL/DEL/non-ASCII are rejected).
    key.bytes().all(|b| (0x21..=0x7e).contains(&b) && b != b',')
}

#[cfg(test)]
fn validate_value(value: &str) -> bool {
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .is_ok()
}

impl Deref for Metadata {
    type Target = HashMap<String, Option<Vec<u8>>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Metadata {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Context passed to a custom upload URL generator.
#[derive(Clone, Copy, Debug)]
pub struct GenerateUrlCtx<'a> {
    /// Request protocol used for the generated URL.
    pub proto: &'a str,
    /// Request host used for the generated URL.
    pub host: &'a str,
    /// Base tus route path.
    pub path: &'a str,
    /// Upload ID being linked.
    pub id: &'a str,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct HostProto<'a> {
    pub(crate) proto: &'a str,
    pub(crate) host: &'a str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metadata_parse_single_key_value() {
        let raw = "filename dGVzdC50eHQ="; // "test.txt" in base64
        let metadata = Metadata::parse_metadata(raw).unwrap();
        assert_eq!(
            metadata.get("filename"),
            Some(&Some("test.txt".as_bytes().to_vec()))
        );
    }

    #[test]
    fn test_metadata_parse_multiple_key_values() {
        let raw = "filename dGVzdC50eHQ=,filetype dGV4dC9wbGFpbg=="; // "test.txt", "text/plain"
        let metadata = Metadata::parse_metadata(raw).unwrap();
        assert_eq!(
            metadata.get("filename"),
            Some(&Some("test.txt".as_bytes().to_vec()))
        );
        assert_eq!(
            metadata.get("filetype"),
            Some(&Some("text/plain".as_bytes().to_vec()))
        );
    }

    #[test]
    fn test_metadata_parse_key_without_value() {
        let raw = "is_private";
        let metadata = Metadata::parse_metadata(raw).unwrap();
        assert_eq!(metadata.get("is_private"), Some(&None));
    }

    #[test]
    fn test_metadata_parse_mixed_keys() {
        let raw = "filename dGVzdC50eHQ=,is_private,size MTAyNA=="; // "test.txt", no value, "1024"
        let metadata = Metadata::parse_metadata(raw).unwrap();
        assert_eq!(
            metadata.get("filename"),
            Some(&Some("test.txt".as_bytes().to_vec()))
        );
        assert_eq!(metadata.get("is_private"), Some(&None));
        assert_eq!(
            metadata.get("size"),
            Some(&Some("1024".as_bytes().to_vec()))
        );
    }

    #[test]
    fn test_metadata_parse_empty_string() {
        let result = Metadata::parse_metadata("");
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ProtocolError::InvalidMetadata
        ));
    }

    #[test]
    fn test_metadata_parse_whitespace_only() {
        let result = Metadata::parse_metadata("   ");
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ProtocolError::InvalidMetadata
        ));
    }

    #[test]
    fn test_metadata_parse_empty_key() {
        let result = Metadata::parse_metadata(" dGVzdA=="); // space at beginning creates empty key
        assert!(result.is_err());
    }

    #[test]
    fn test_metadata_parse_key_with_space() {
        // Keys cannot contain spaces
        let result = Metadata::parse_metadata("file name dGVzdA==");
        assert!(result.is_err());
    }

    #[test]
    fn test_metadata_parse_key_rejects_control_characters() {
        // Keys with CR / LF / NUL / DEL must be rejected so they cannot later be
        // round-tripped into a response `Upload-Metadata` header value (which
        // would otherwise either panic during header construction or, if a
        // future caller built the header without validation, allow header
        // injection).
        for raw in [
            "foo\rbar dGVzdA==",
            "foo\nbar dGVzdA==",
            "foo\0bar dGVzdA==",
            "foo\x7fbar dGVzdA==",
            "foo\tbar dGVzdA==",
        ] {
            let result = Metadata::parse_metadata(raw);
            assert!(result.is_err(), "expected reject for raw = {raw:?}");
        }
    }

    #[test]
    fn test_metadata_parse_key_rejects_non_ascii() {
        // Non-ASCII keys are not valid header value bytes; reject at parse so
        // we never try to re-emit them.
        let result = Metadata::parse_metadata("名前 dGVzdA==");
        assert!(result.is_err());
    }

    #[test]
    fn test_metadata_parse_key_with_comma() {
        // Commas are used as separators - "file,name dGVzdA==" is parsed as:
        // - "file" (key without value)
        // - "name dGVzdA==" (key "name" with base64 value)
        let raw = "file,name dGVzdA==";
        let result = Metadata::parse_metadata(raw).unwrap();
        assert_eq!(result.get("file"), Some(&None));
        assert_eq!(result.get("name"), Some(&Some("test".as_bytes().to_vec())));
    }

    #[test]
    fn test_metadata_parse_duplicate_keys() {
        let raw = "filename dGVzdDE=,filename dGVzdDI="; // "test1", "test2"
        let result = Metadata::parse_metadata(raw);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ProtocolError::InvalidMetadata
        ));
    }

    #[test]
    fn test_metadata_parse_invalid_base64() {
        let raw = "filename !!!invalid!!!";
        let result = Metadata::parse_metadata(raw);
        assert!(result.is_err());
    }

    #[test]
    fn test_metadata_parse_too_many_tokens() {
        let raw = "key value extra";
        let result = Metadata::parse_metadata(raw);
        assert!(result.is_err());
    }

    #[test]
    fn test_metadata_stringify_single_key_value() {
        let mut metadata = Metadata::default();
        metadata.insert("filename".to_owned(), Some("test.txt".as_bytes().to_vec()));
        let result = Metadata::stringify(metadata);
        assert_eq!(result, "filename dGVzdC50eHQ=");
    }

    #[test]
    fn test_metadata_stringify_key_without_value() {
        let mut metadata = Metadata::default();
        metadata.insert("is_private".to_owned(), None);
        let result = Metadata::stringify(metadata);
        assert_eq!(result, "is_private");
    }

    #[test]
    fn test_metadata_stringify_multiple_keys() {
        let mut metadata = Metadata::default();
        metadata.insert("filename".to_owned(), Some("test.txt".as_bytes().to_vec()));
        metadata.insert("is_private".to_owned(), None);
        let result = Metadata::stringify(metadata);
        // Order may vary due to HashMap, so check both parts are present
        assert!(result.contains("filename dGVzdC50eHQ="));
        assert!(result.contains("is_private"));
        assert!(result.contains(", "));
    }

    #[test]
    fn test_metadata_stringify_empty() {
        let metadata = Metadata::default();
        let result = Metadata::stringify(metadata);
        assert_eq!(result, "");
    }

    #[test]
    fn test_metadata_roundtrip() {
        let original = "filename dGVzdC50eHQ=";
        let parsed = Metadata::parse_metadata(original).unwrap();
        let stringified = Metadata::stringify(parsed);
        assert_eq!(stringified, original);
    }

    #[test]
    fn metadata_roundtrip_preserves_binary_empty_and_valueless_values() {
        let metadata = Metadata(HashMap::from([
            ("binary".to_owned(), Some(vec![0xff, 0, 0x80])),
            ("unicode".to_owned(), Some("文件".as_bytes().to_vec())),
            ("empty".to_owned(), Some(Vec::new())),
            ("flag".to_owned(), None),
        ]));
        let serialized = Metadata::stringify(metadata.clone());
        let parsed = Metadata::parse_metadata(&serialized).unwrap();
        assert_eq!(parsed.0, metadata.0);
        assert_eq!(
            Metadata::parse_metadata("binary /w==")
                .unwrap()
                .get("binary"),
            Some(&Some(vec![0xff]))
        );
    }

    #[test]
    fn metadata_text_access_is_strict_and_preserves_empty_values() {
        let metadata =
            Metadata::parse_metadata("binary /w==, text 5paH5Lu2, empty , flag").unwrap();
        assert!(metadata.get_text("binary").is_err());
        assert_eq!(metadata.get_text("text").unwrap(), Some("文件"));
        assert_eq!(metadata.get_text("empty").unwrap(), Some(""));
        assert_eq!(metadata.get_text("flag").unwrap(), None);
        assert_eq!(metadata.get_text("missing").unwrap(), None);
        assert_eq!(metadata.get("flag"), Some(&None));
        assert_eq!(metadata.get("empty"), Some(&Some(Vec::new())));
    }

    #[test]
    fn test_metadata_deref() {
        let mut metadata = Metadata::default();
        metadata.insert("key".to_owned(), Some("value".as_bytes().to_vec()));

        // Test Deref
        assert!(metadata.contains_key("key"));
        assert_eq!(metadata.len(), 1);

        // Test DerefMut
        metadata.insert("key2".to_owned(), None);
        assert_eq!(metadata.len(), 2);
    }

    #[test]
    fn test_metadata_parse_utf8_value() {
        // "文件" (Chinese for "file") in base64
        let raw = "name 5paH5Lu2";
        let metadata = Metadata::parse_metadata(raw).unwrap();
        assert_eq!(
            metadata.get("name"),
            Some(&Some("文件".as_bytes().to_vec()))
        );
    }

    #[test]
    fn test_metadata_parse_special_characters_in_value() {
        // "hello\nworld" in base64
        let raw = "content aGVsbG8Kd29ybGQ=";
        let metadata = Metadata::parse_metadata(raw).unwrap();
        assert_eq!(
            metadata.get("content"),
            Some(&Some("hello\nworld".as_bytes().to_vec()))
        );
    }

    #[test]
    fn test_validate_key_valid() {
        assert!(validate_key("filename"));
        assert!(validate_key("file-name"));
        assert!(validate_key("file_name"));
        assert!(validate_key("fileName123"));
        assert!(validate_key("a"));
    }

    #[test]
    fn test_validate_key_invalid() {
        assert!(!validate_key(""));
        assert!(!validate_key("file name")); // contains space
        assert!(!validate_key("file,name")); // contains comma
    }

    #[test]
    fn test_validate_value_valid() {
        assert!(validate_value("")); // explicit empty value
        assert!(validate_value("dGVzdA==")); // "test"
        assert!(validate_value("aGVsbG8=")); // "hello"
        assert!(validate_value("YQ==")); // "a"
    }

    #[test]
    fn test_validate_value_invalid() {
        assert!(!validate_value("!!!")); // invalid base64
        assert!(!validate_value("not base64!")); // invalid base64
    }

    #[test]
    fn test_apply_common_headers() {
        let req = Request::new();
        let opts = TusOptions::default();
        let mut headers = HeaderMap::new();
        apply_common_headers(&req, &opts, &mut headers);

        assert_eq!(headers.get(H_TUS_RESUMABLE).unwrap(), TUS_VERSION);
        assert_eq!(headers.get("access-control-allow-origin").unwrap(), "*");
        assert!(
            headers
                .get("access-control-expose-headers")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Upload-Offset")
        );
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    }

    #[test]
    fn test_apply_options_headers() {
        let req = Request::new();
        let opts = TusOptions::default();
        let mut headers = HeaderMap::new();
        apply_options_headers(&req, &opts, &mut headers);

        assert_eq!(headers.get("access-control-allow-origin").unwrap(), "*");
        assert!(
            headers
                .get("access-control-expose-headers")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Tus-Resumable")
        );
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        // Should NOT have tus-resumable header
        assert!(headers.get(H_TUS_RESUMABLE).is_none());
    }

    #[test]
    fn test_apply_common_headers_uses_cors_allowlist() {
        let mut req = Request::new();
        req.headers_mut().insert(
            "origin",
            HeaderValue::from_static("https://app.example.com"),
        );
        let opts = TusOptions {
            allowed_origins: vec!["https://app.example.com".to_owned()],
            allowed_credentials: true,
            exposed_headers: vec!["X-Upload-Id".to_owned()],
            ..TusOptions::default()
        };
        let mut headers = HeaderMap::new();

        apply_common_headers(&req, &opts, &mut headers);

        assert_eq!(
            headers.get("access-control-allow-origin").unwrap(),
            "https://app.example.com"
        );
        assert_eq!(
            headers.get("access-control-allow-credentials").unwrap(),
            "true"
        );
        assert_eq!(headers.get("vary").unwrap(), "Origin");
        assert!(
            headers
                .get("access-control-expose-headers")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("X-Upload-Id")
        );
    }

    #[test]
    fn test_apply_common_headers_never_reflects_with_wildcard_credentials() {
        // Empty allowlist + credentials must not reflect the request Origin.
        let mut req = Request::new();
        req.headers_mut().insert(
            "origin",
            HeaderValue::from_static("https://evil.example.com"),
        );
        let opts = TusOptions {
            allowed_origins: vec![],
            allowed_credentials: true,
            ..TusOptions::default()
        };
        let mut headers = HeaderMap::new();

        apply_common_headers(&req, &opts, &mut headers);

        assert_eq!(headers.get("access-control-allow-origin").unwrap(), "*");
        // `*` must never be paired with credentials.
        assert!(headers.get("access-control-allow-credentials").is_none());
    }

    #[test]
    fn test_apply_common_headers_listed_origin_wins_over_wildcard() {
        // With both `*` and a trusted origin listed, a request from the trusted
        // origin must still get its exact value reflected plus credentials.
        let mut req = Request::new();
        req.headers_mut().insert(
            "origin",
            HeaderValue::from_static("https://app.example.com"),
        );
        let opts = TusOptions {
            allowed_origins: vec!["*".to_owned(), "https://app.example.com".to_owned()],
            allowed_credentials: true,
            ..TusOptions::default()
        };
        let mut headers = HeaderMap::new();

        apply_common_headers(&req, &opts, &mut headers);

        assert_eq!(
            headers.get("access-control-allow-origin").unwrap(),
            "https://app.example.com"
        );
        assert_eq!(
            headers.get("access-control-allow-credentials").unwrap(),
            "true"
        );
    }

    #[test]
    fn test_apply_common_headers_rejects_unlisted_origin() {
        let mut req = Request::new();
        req.headers_mut().insert(
            "origin",
            HeaderValue::from_static("https://evil.example.com"),
        );
        let opts = TusOptions {
            allowed_origins: vec!["https://app.example.com".to_owned()],
            ..TusOptions::default()
        };
        let mut headers = HeaderMap::new();

        apply_common_headers(&req, &opts, &mut headers);

        assert!(headers.get("access-control-allow-origin").is_none());
        assert_eq!(headers.get("vary").unwrap(), "Origin");
    }

    #[test]
    fn test_generate_url_ctx_fields() {
        let ctx = GenerateUrlCtx {
            proto: "https",
            host: "example.com",
            path: "/uploads",
            id: "abc123",
        };
        assert_eq!(ctx.proto, "https");
        assert_eq!(ctx.host, "example.com");
        assert_eq!(ctx.path, "/uploads");
        assert_eq!(ctx.id, "abc123");
    }

    #[test]
    fn test_host_proto_fields() {
        let hp = HostProto {
            proto: "https",
            host: "example.com",
        };
        assert_eq!(hp.proto, "https");
        assert_eq!(hp.host, "example.com");
    }

    #[test]
    fn test_metadata_parse_enforces_entry_and_length_bounds() {
        let max_entries = (0..MAX_UPLOAD_METADATA_ENTRIES)
            .map(|i| format!("k{i} YQ=="))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            Metadata::parse_metadata(&max_entries).unwrap().len(),
            MAX_UPLOAD_METADATA_ENTRIES
        );

        let too_many_entries = (0..=MAX_UPLOAD_METADATA_ENTRIES)
            .map(|i| format!("k{i} YQ=="))
            .collect::<Vec<_>>()
            .join(",");
        assert!(matches!(
            Metadata::parse_metadata(&too_many_entries),
            Err(ProtocolError::InvalidMetadata)
        ));

        let oversized_value = base64::engine::general_purpose::STANDARD
            .encode(vec![b'x'; MAX_UPLOAD_METADATA_HEADER_LEN]);
        let oversized_header = format!("blob {oversized_value}");
        assert!(oversized_header.len() > MAX_UPLOAD_METADATA_HEADER_LEN);
        assert!(matches!(
            Metadata::parse_metadata(&oversized_header),
            Err(ProtocolError::InvalidMetadata)
        ));
    }
}
