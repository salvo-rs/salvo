use salvo_core::http::HeaderValue;

use crate::TUS_VERSION;
use crate::error::ProtocolError;

/// Validates a `Tus-Resumable` header value.
pub fn check_tus_version(v: Option<&str>) -> Result<(), ProtocolError> {
    let v = v.ok_or(ProtocolError::MissingTusResumable)?;
    if v != TUS_VERSION {
        return Err(ProtocolError::UnsupportedTusVersion(v.to_owned()));
    }
    Ok(())
}

/// Parses a required unsigned integer header.
pub fn parse_u64(v: Option<&str>, name: &'static str) -> Result<u64, ProtocolError> {
    let s = v.ok_or(ProtocolError::MissingHeader(name))?;
    s.parse::<u64>()
        .map_err(|_| ProtocolError::InvalidInt(name))
}

/// Normalizes a route path to start with `/` and omit trailing slashes.
#[must_use]
pub fn normalize_path(p: &str) -> String {
    if p.is_empty() {
        return "/".to_owned();
    }
    let mut out = p.to_owned();
    if !out.starts_with('/') {
        out = format!("/{out}");
    }
    if out.len() > 1 {
        out = out.trim_end_matches('/').to_owned();
    }
    out
}

/// Validate that an upload ID is safe to use in file paths.
/// Returns true if the ID contains only safe characters (alphanumeric, dash, underscore).
/// This prevents path traversal attacks via malicious upload IDs.
#[must_use]
pub fn is_safe_upload_id(id: &str) -> bool {
    // Reject empty or excessively long IDs. A length cap bounds the resulting file
    // path length and limits abuse of the endpoint with attacker-chosen IDs.
    if id.is_empty() || id.len() > 256 {
        return false;
    }
    // Only allow alphanumeric characters, dashes, and underscores
    id.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.']);
    let numbered = stem.get(..3).is_some_and(|prefix| {
        prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT")
    }) && matches!(
        stem.get(3..),
        Some(
            "1" | "2"
                | "3"
                | "4"
                | "5"
                | "6"
                | "7"
                | "8"
                | "9"
                | "\u{00b9}"
                | "\u{00b2}"
                | "\u{00b3}"
        )
    );
    numbered
        || ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
            .iter()
            .any(|r| stem.eq_ignore_ascii_case(r))
}

/// Sanitize a path component to remove potentially dangerous sequences.
/// Returns None if the path component is unsafe.
#[must_use]
pub fn sanitize_path_component(component: &str) -> Option<&str> {
    let component = component.trim();

    // Reject empty components and path traversal sequences
    if component.is_empty() || component == "." || component == ".." {
        return None;
    }

    // Reject trailing dots or spaces (problematic on Windows filesystems)
    if component.ends_with('.') || component.ends_with(' ') {
        return None;
    }

    // Reject null bytes, ASCII control chars, path separators, and Windows-invalid chars
    if component.chars().any(|c| {
        c == '\0'
            || c.is_ascii_control()
            || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return None;
    }

    // Reject Windows reserved device names (including with extensions like CON.txt)
    if is_windows_reserved_device_name(component) {
        return None;
    }

    Some(component)
}

/// Returns `true` when `value` matches the expected header value.
#[must_use]
pub fn validate_header(name: &'static str, value: Option<&HeaderValue>) -> bool {
    match value {
        Some(v) => {
            if let Ok(s) = v.to_str() {
                s.trim().eq_ignore_ascii_case(name)
            } else {
                false
            }
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::HeaderValue;

    use super::*;

    #[test]
    fn test_check_tus_version_valid() {
        assert!(check_tus_version(Some("1.0.0")).is_ok());
    }

    #[test]
    fn test_check_tus_version_missing() {
        let result = check_tus_version(None);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ProtocolError::MissingTusResumable
        ));
    }

    #[test]
    fn test_check_tus_version_unsupported() {
        let result = check_tus_version(Some("2.0.0"));
        assert!(result.is_err());
        match result.unwrap_err() {
            ProtocolError::UnsupportedTusVersion(v) => assert_eq!(v, "2.0.0"),
            _ => panic!("Expected UnsupportedTusVersion error"),
        }
    }

    #[test]
    fn test_check_tus_version_invalid_format() {
        let result = check_tus_version(Some("1.0"));
        assert!(result.is_err());

        let result = check_tus_version(Some(""));
        assert!(result.is_err());

        let result = check_tus_version(Some("abc"));
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_u64_valid() {
        assert_eq!(parse_u64(Some("0"), "test").unwrap(), 0);
        assert_eq!(parse_u64(Some("123"), "test").unwrap(), 123);
        assert_eq!(
            parse_u64(Some("18446744073709551615"), "test").unwrap(),
            u64::MAX
        );
    }

    #[test]
    fn test_parse_u64_missing() {
        let result = parse_u64(None, "Upload-Length");
        assert!(result.is_err());
        match result.unwrap_err() {
            ProtocolError::MissingHeader(name) => assert_eq!(name, "Upload-Length"),
            _ => panic!("Expected MissingHeader error"),
        }
    }

    #[test]
    fn test_parse_u64_invalid() {
        let result = parse_u64(Some("abc"), "Upload-Length");
        assert!(result.is_err());
        match result.unwrap_err() {
            ProtocolError::InvalidInt(name) => assert_eq!(name, "Upload-Length"),
            _ => panic!("Expected InvalidInt error"),
        }

        // Negative numbers
        let result = parse_u64(Some("-1"), "test");
        assert!(result.is_err());

        // Floating point
        let result = parse_u64(Some("1.5"), "test");
        assert!(result.is_err());

        // Empty string
        let result = parse_u64(Some(""), "test");
        assert!(result.is_err());

        // Overflow
        let result = parse_u64(Some("18446744073709551616"), "test");
        assert!(result.is_err());
    }

    #[test]
    fn test_normalize_path_empty() {
        assert_eq!(normalize_path(""), "/");
    }

    #[test]
    fn test_normalize_path_root() {
        assert_eq!(normalize_path("/"), "/");
    }

    #[test]
    fn test_normalize_path_adds_leading_slash() {
        assert_eq!(normalize_path("uploads"), "/uploads");
        assert_eq!(normalize_path("api/tus"), "/api/tus");
    }

    #[test]
    fn test_normalize_path_removes_trailing_slash() {
        assert_eq!(normalize_path("/uploads/"), "/uploads");
        assert_eq!(normalize_path("/api/tus/"), "/api/tus");
        assert_eq!(normalize_path("uploads/"), "/uploads");
    }

    #[test]
    fn test_normalize_path_multiple_trailing_slashes() {
        assert_eq!(normalize_path("/uploads///"), "/uploads");
    }

    #[test]
    fn test_normalize_path_already_normalized() {
        assert_eq!(normalize_path("/uploads"), "/uploads");
        assert_eq!(normalize_path("/api/v1/tus"), "/api/v1/tus");
    }

    #[test]
    fn test_normalize_path_complex() {
        assert_eq!(normalize_path("api/v1/uploads/"), "/api/v1/uploads");
        assert_eq!(normalize_path("/a/b/c/d"), "/a/b/c/d");
    }

    #[test]
    fn test_validate_header_valid() {
        let header = HeaderValue::from_static("application/offset+octet-stream");
        assert!(validate_header(
            "application/offset+octet-stream",
            Some(&header)
        ));
    }

    #[test]
    fn test_validate_header_case_insensitive() {
        let header = HeaderValue::from_static("APPLICATION/OFFSET+OCTET-STREAM");
        assert!(validate_header(
            "application/offset+octet-stream",
            Some(&header)
        ));

        let header = HeaderValue::from_static("Application/Offset+Octet-Stream");
        assert!(validate_header(
            "application/offset+octet-stream",
            Some(&header)
        ));
    }

    #[test]
    fn test_validate_header_with_whitespace() {
        let header = HeaderValue::from_static("  application/offset+octet-stream  ");
        assert!(validate_header(
            "application/offset+octet-stream",
            Some(&header)
        ));
    }

    #[test]
    fn test_validate_header_none() {
        assert!(!validate_header("application/offset+octet-stream", None));
    }

    #[test]
    fn test_validate_header_mismatch() {
        let header = HeaderValue::from_static("text/plain");
        assert!(!validate_header("application/json", Some(&header)));
    }

    #[test]
    fn test_validate_header_empty() {
        let header = HeaderValue::from_static("");
        assert!(!validate_header("application/json", Some(&header)));
    }

    #[test]
    fn test_is_safe_upload_id_valid() {
        assert!(is_safe_upload_id("abc123"));
        assert!(is_safe_upload_id("ABC-123"));
        assert!(is_safe_upload_id("test_file_id"));
        assert!(is_safe_upload_id("a1b2c3d4-e5f6-7890-abcd-ef1234567890"));
    }

    #[test]
    fn test_is_safe_upload_id_invalid() {
        assert!(!is_safe_upload_id(""));
        assert!(!is_safe_upload_id("../parent"));
        assert!(!is_safe_upload_id("path/traversal"));
        assert!(!is_safe_upload_id("path\\traversal"));
        assert!(!is_safe_upload_id("file.txt"));
        assert!(!is_safe_upload_id("id with spaces"));
        assert!(!is_safe_upload_id("id\0null"));
    }

    #[test]
    fn test_sanitize_path_component_valid() {
        assert_eq!(sanitize_path_component("file"), Some("file"));
        assert_eq!(sanitize_path_component("file-name"), Some("file-name"));
        assert_eq!(sanitize_path_component("  file  "), Some("file"));
    }

    #[test]
    fn test_sanitize_path_component_invalid() {
        assert_eq!(sanitize_path_component(""), None);
        assert_eq!(sanitize_path_component("."), None);
        assert_eq!(sanitize_path_component(".."), None);
        assert_eq!(sanitize_path_component("path/file"), None);
        assert_eq!(sanitize_path_component("path\\file"), None);
        assert_eq!(sanitize_path_component("C:file"), None);
        assert_eq!(sanitize_path_component("file:stream"), None);
        assert_eq!(sanitize_path_component("file\0name"), None);
        assert_eq!(sanitize_path_component("file\nname"), None);
        assert_eq!(sanitize_path_component("file\x1fname"), None);
        for bad in [
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "file.",
            "file.. ",
            "CON",
            "con.txt",
            "CON .txt",
            "CON.. .txt",
            "PRN",
            "AUX.log",
            "NUL",
            "CONIN$",
            "conin$.txt",
            "CONOUT$",
            "conout$ .log",
            "COM1",
            "com9.dat",
            "COM\u{00b9}",
            "com\u{00b2}.txt",
            "COM\u{00b3} .bin",
            "LPT1",
            "lpt9.txt",
            "LPT\u{00b9}",
            "lpt\u{00b2}.dat",
            "LPT\u{00b3}",
        ] {
            assert_eq!(
                sanitize_path_component(bad),
                None,
                "expected invalid component to be rejected: {bad}"
            );
        }
    }
}
