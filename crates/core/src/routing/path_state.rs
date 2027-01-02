use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter};
use std::ops::Range;

use smallvec::SmallVec;

use super::PathParams;
use super::path_params::CapturedPath;

type PathParts = SmallVec<PathPart, 8>;

#[derive(Clone, Debug, Eq, PartialEq)]
struct PathPart {
    raw: Range<usize>,
    decoded: Option<Box<str>>,
}
impl PathPart {
    #[inline]
    fn as_str<'a>(&'a self, source: &'a str) -> &'a str {
        self.decoded.as_deref().unwrap_or(&source[self.raw.clone()])
    }

    #[inline]
    fn len(&self) -> usize {
        self.decoded.as_deref().map_or(self.raw.len(), str::len)
    }

    /// Map a decoded byte offset back to the original URI segment.
    fn raw_suffix<'a>(&self, source: &'a str, offset: usize) -> Option<&'a str> {
        let raw = source.get(self.raw.clone())?;
        if self.decoded.is_none() || offset == 0 {
            return raw.get(offset..);
        }
        // Each valid percent triplet contributes one decoded UTF-8 byte.
        let mut start = 0;
        for _ in 0..offset {
            start += match raw.as_bytes().get(start..)? {
                [b'%', hi, lo, ..] if hi.is_ascii_hexdigit() && lo.is_ascii_hexdigit() => 3,
                [] => return None,
                _ => 1,
            };
        }
        raw.get(start..)
    }
}

#[doc(hidden)]
#[derive(Clone)]
pub struct PathState<'a> {
    path: Cow<'a, str>,
    parts: PathParts,
    /// (row, col), where col is a decoded UTF-8 byte offset in the current part.
    pub(crate) cursor: (usize, usize),
    pub(crate) params: PathParams,
    #[cfg(feature = "matched-path")]
    pub(crate) matched_parts: Vec<String>,
    #[cfg(feature = "matched-path")]
    pub(crate) record_matched_parts: bool,
    pub(crate) end_slash: bool, // For rest match, we want include the last slash.
    pub(crate) once_ended: bool, /* Once it has ended, used to determine whether the error code
                                 * returned is 404 or 405. */
    valid_path: bool,
    input_is_decoded: bool,
}

/// A lightweight transaction boundary for path matching.
#[derive(Clone, Copy)]
pub(crate) struct PathCheckpoint {
    cursor: (usize, usize),
    params: (usize, bool, usize),
    end_slash: bool,
    #[cfg(feature = "matched-path")]
    matched_parts_len: usize,
}
impl<'a> Debug for PathState<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let parts = self.parts_iter().collect::<Vec<_>>();
        let mut debug = f.debug_struct("PathState");
        debug
            .field("parts", &parts)
            .field("cursor", &self.cursor)
            .field("params", &self.params);
        #[cfg(feature = "matched-path")]
        debug.field("matched_parts", &self.matched_parts);
        debug
            .field("end_slash", &self.end_slash)
            .field("once_ended", &self.once_ended)
            .field("valid_path", &self.valid_path)
            .field("input_is_decoded", &self.input_is_decoded)
            .finish()
    }
}
impl<'a, 'b> PartialEq<PathState<'b>> for PathState<'a> {
    fn eq(&self, other: &PathState<'b>) -> bool {
        if !self.parts_iter().eq(other.parts_iter()) {
            return false;
        }
        if self.cursor != other.cursor
            || self.params != other.params
            || self.end_slash != other.end_slash
            || self.once_ended != other.once_ended
            || self.valid_path != other.valid_path
            || self.input_is_decoded != other.input_is_decoded
        {
            return false;
        }
        #[cfg(feature = "matched-path")]
        if self.matched_parts != other.matched_parts {
            return false;
        }
        true
    }
}
impl<'a> Eq for PathState<'a> {}
impl<'a> PathState<'a> {
    pub(crate) fn checkpoint(&self) -> PathCheckpoint {
        PathCheckpoint {
            cursor: self.cursor,
            params: self.params.snapshot(),
            end_slash: self.end_slash,
            #[cfg(feature = "matched-path")]
            matched_parts_len: self.matched_parts.len(),
        }
    }

    pub(crate) fn rollback(&mut self, checkpoint: PathCheckpoint) {
        self.cursor = checkpoint.cursor;
        self.params.rollback(checkpoint.params);
        self.end_slash = checkpoint.end_slash;
        #[cfg(feature = "matched-path")]
        self.matched_parts.truncate(checkpoint.matched_parts_len);
        // `once_ended` accumulates path matches across failed router branches
        // to distinguish 405 from 404, so it is intentionally not rolled back.
    }

    /// Creates a new owned `PathState` from a borrowed path.
    #[inline]
    #[must_use]
    #[deprecated(
        since = "0.93.0",
        note = "use PathState::from_owned_path or PathState::from_borrowed_path to make ownership explicit"
    )]
    pub fn new(url_path: &str) -> Self {
        Self::from_owned_path(url_path.to_owned())
    }

    /// Creates a new `PathState` by borrowing the supplied path.
    ///
    /// Use this only when the borrowed path outlives the routing operation and is
    /// not borrowed from the same [`Request`](crate::http::Request) that will be
    /// passed mutably to router detection.
    #[inline]
    #[must_use]
    pub fn from_borrowed_path(path: &'a str) -> Self {
        Self::from_cow_path(Cow::Borrowed(path))
    }

    /// Creates a new `PathState` from an owned path without copying it.
    #[inline]
    #[must_use]
    pub fn from_owned_path(path: String) -> Self {
        Self::from_cow_path(Cow::Owned(path))
    }

    /// Creates a new `PathState` from a copy-on-write path.
    #[inline]
    #[must_use]
    pub fn from_cow_path(path: Cow<'a, str>) -> Self {
        Self::parse::<true>(path, false, false)
    }

    pub(crate) fn for_service_with_options(
        path: &'a str,
        reject_dot_segments: bool,
        reject_encoded_backslashes: bool,
    ) -> Option<Self> {
        let state = Self::parse::<true>(
            Cow::Borrowed(path),
            reject_dot_segments,
            reject_encoded_backslashes,
        );
        state.is_valid_path().then_some(state)
    }

    pub(crate) fn from_decoded_path(path: &'a str) -> Self {
        Self::parse::<false>(Cow::Borrowed(path), false, false)
    }

    fn parse<const DECODE: bool>(
        path: Cow<'a, str>,
        reject_dot_segments: bool,
        reject_encoded_backslashes: bool,
    ) -> Self {
        let end_slash = path.ends_with('/');
        let (parts, valid_path) = parse_path_parts_with_options::<DECODE>(
            &path,
            reject_dot_segments,
            reject_encoded_backslashes,
        );
        Self {
            path,
            parts,
            cursor: (0, 0),
            params: PathParams::new(),
            end_slash,
            once_ended: false,
            valid_path,
            input_is_decoded: !DECODE,
            #[cfg(feature = "matched-path")]
            matched_parts: vec![],
            #[cfg(feature = "matched-path")]
            record_matched_parts: true,
        }
    }

    #[inline]
    pub(crate) fn is_valid_path(&self) -> bool {
        self.valid_path
    }

    pub(crate) fn normalize_request_path(path: &str) -> Option<Cow<'_, str>> {
        normalize_request_path(path)
    }

    #[inline]
    #[must_use]
    pub fn pick(&self) -> Option<&str> {
        match self.parts.get(self.cursor.0) {
            None => None,
            Some(part) => {
                let part = part.as_str(&self.path);
                if self.cursor.1 >= part.len() {
                    let row = self.cursor.0 + 1;
                    self.parts.get(row).map(|s| s.as_str(&self.path))
                } else {
                    part.get(self.cursor.1..)
                }
            }
        }
    }

    #[inline]
    #[must_use]
    pub fn all_rest(&self) -> Option<Cow<'_, str>> {
        if let Some(picked) = self.pick() {
            if self.cursor.0 >= self.parts.len() - 1 {
                if self.end_slash {
                    Some(Cow::Owned(format!("{picked}/")))
                } else {
                    Some(Cow::Borrowed(picked))
                }
            } else {
                let rest = &self.parts[self.cursor.0 + 1..];
                let trailing = usize::from(self.end_slash);
                let cap = picked.len() + rest.iter().map(|s| s.len() + 1).sum::<usize>() + trailing;
                let mut buf = String::with_capacity(cap);
                buf.push_str(picked);
                for part in rest {
                    buf.push('/');
                    buf.push_str(part.as_str(&self.path));
                }
                if self.end_slash {
                    buf.push('/');
                }
                Some(Cow::Owned(buf))
            }
        } else {
            None
        }
    }

    /// Capture the normalized remainder and its segment boundaries together.
    /// Validate the full tail before committing any captures or advancing.
    pub(crate) fn capture_tail(&mut self, name: &str, accepts: impl FnOnce(&str) -> bool) -> bool {
        let Some(parts) = self.parts.get(self.cursor.0..) else {
            return false;
        };
        if self.params.greedy()
            || (name.starts_with("*?") && parts.len() > 1)
            || (name.starts_with("*+") && parts.is_empty())
        {
            return false;
        }
        // A wildcard at the end captures zero segments, including for "/".
        if parts.is_empty() {
            if !accepts("") {
                return false;
            }
            self.params
                .insert_tail_tracked(name, String::new(), CapturedPath::default());
            return true;
        }
        let count = parts.len() + usize::from(self.end_slash);
        let len = parts.iter().map(PathPart::len).sum::<usize>() + (count - 1);
        let Some(len) = len.checked_sub(self.cursor.1) else {
            return false;
        };
        let mut value = String::with_capacity(len);
        let mut ranges = Vec::with_capacity(count);
        let mut encoded = (!self.input_is_decoded).then(|| String::with_capacity(len));
        let mut offset = self.cursor.1;
        for part in parts {
            let Some(segment) = part.as_str(&self.path).get(offset..) else {
                return false;
            };
            if !ranges.is_empty() {
                value.push('/');
            }
            let start = value.len();
            value.push_str(segment);
            ranges.push(start..value.len());
            if let Some(encoded) = &mut encoded {
                let Some(raw) = part.raw_suffix(&self.path, offset) else {
                    return false;
                };
                if start > 0 {
                    encoded.push('/');
                }
                encoded.push_str(raw);
            }
            offset = 0;
        }
        if self.end_slash {
            value.push('/');
            ranges.push(value.len()..value.len());
            if let Some(encoded) = &mut encoded {
                encoded.push('/');
            }
        }
        if !accepts(&value) {
            return false;
        }
        self.params.insert_tail_tracked(
            name,
            value,
            CapturedPath {
                index: 0,
                ranges,
                encoded: encoded.map(Into::into).unwrap_or_default(),
            },
        );
        self.cursor = (self.parts.len(), 0);
        true
    }

    #[inline]
    pub fn forward(&mut self, steps: usize) {
        let mut steps = steps + self.cursor.1;
        while let Some(part) = self.parts.get(self.cursor.0) {
            let len = part.len();
            if len > steps {
                self.cursor.1 = steps;
                return;
            } else {
                steps -= len;
                self.cursor = (self.cursor.0 + 1, 0);
            }
        }
    }

    #[inline]
    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.cursor.0 >= self.parts.len()
    }

    #[inline]
    pub(crate) fn parts_len(&self) -> usize {
        self.parts.len()
    }

    #[inline]
    pub(crate) fn segment_at(&self, index: usize) -> Option<&str> {
        self.parts.get(index).map(|part| part.as_str(&self.path))
    }

    #[cfg(feature = "routing-regex")]
    #[inline]
    pub(crate) fn segment_and_params(&mut self, index: usize) -> (Option<&str>, &mut PathParams) {
        let seg = self.parts.get(index).map(|part| part.as_str(&self.path));
        (seg, &mut self.params)
    }

    #[inline]
    fn parts_iter(&self) -> impl Iterator<Item = &str> + '_ {
        self.parts.iter().map(|part| part.as_str(&self.path))
    }

    #[inline]
    pub(crate) fn parts(&self) -> impl Iterator<Item = &str> + '_ {
        self.parts_iter()
    }
}

fn parse_path_parts<const DECODE: bool>(
    path: &str,
    reject_dot_segments: bool,
) -> (PathParts, bool) {
    parse_path_parts_with_options::<DECODE>(path, reject_dot_segments, false)
}

fn parse_path_parts_with_options<const DECODE: bool>(
    path: &str,
    reject_dot_segments: bool,
    reject_encoded_backslashes: bool,
) -> (PathParts, bool) {
    let mut parts = PathParts::new();
    let mut valid_path = true;
    let end = path.trim_end_matches('/').len();
    let mut cursor = path.len() - path.trim_start_matches('/').len();
    while cursor < end {
        while cursor < end && path.as_bytes()[cursor] == b'/' {
            cursor += 1;
        }
        let start = cursor;
        while cursor < end && path.as_bytes()[cursor] != b'/' {
            cursor += 1;
        }
        if start == cursor {
            continue;
        }
        let raw = &path[start..cursor];
        let decoded = if DECODE && raw.as_bytes().contains(&b'%') {
            let Ok(decoded) = percent_encoding::percent_decode_str(raw).decode_utf8() else {
                return (parts, false);
            };
            decoded
        } else {
            Cow::Borrowed(raw)
        };
        if raw.contains('\\')
            || decoded.contains('\0')
            || (reject_encoded_backslashes && decoded.contains('\\'))
        {
            valid_path = false;
        }
        match decoded.as_ref() {
            "." | ".." if reject_dot_segments => return (parts, false),
            "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(PathPart {
                raw: start..cursor,
                decoded: match decoded {
                    Cow::Borrowed(_) => None,
                    Cow::Owned(value) => Some(value.into_boxed_str()),
                },
            }),
        }
    }
    (parts, valid_path)
}

pub(crate) fn normalize_request_path(path: &str) -> Option<Cow<'_, str>> {
    if path == "*" {
        return Some(Cow::Borrowed("*"));
    }
    if path == "/" {
        return Some(Cow::Borrowed("/"));
    }
    if path.starts_with('/')
        && !path.ends_with('/')
        && !path
            .as_bytes()
            .iter()
            .any(|&b| matches!(b, b'%' | b'\\' | b'\0'))
        && path[1..]
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
    {
        return Some(Cow::Borrowed(path));
    }

    let (parts, valid_path) = parse_path_parts::<true>(path, false);
    if !valid_path {
        return None;
    }
    if parts.is_empty() {
        return Some(Cow::Borrowed("/"));
    }

    let cap = parts.iter().map(|part| part.len() + 1).sum::<usize>();
    let mut normalized = String::with_capacity(cap);
    for part in &parts {
        normalized.push('/');
        let seg = part.as_str(path);
        if seg
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b'/' | b'%' | b'?' | b'#'))
        {
            for ch in seg.chars() {
                match ch {
                    '/' => normalized.push_str("%2F"),
                    '%' => normalized.push_str("%25"),
                    '?' => normalized.push_str("%3F"),
                    '#' => normalized.push_str("%23"),
                    c if c.is_ascii_control() => {
                        let _ = std::fmt::Write::write_fmt(
                            &mut normalized,
                            format_args!("%{:02X}", c as u8),
                        );
                    }
                    c => normalized.push(c),
                }
            }
        } else {
            normalized.push_str(seg);
        }
    }
    Some(Cow::Owned(normalized))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::PathState;

    #[test]
    fn constructors_make_path_ownership_explicit() {
        let borrowed = PathState::from_borrowed_path("plain");
        assert!(matches!(borrowed.path, Cow::Borrowed("plain")));
        assert!(!borrowed.parts.spilled());

        let eight = PathState::from_borrowed_path("/a/b/c/d/e/f/g/h");
        assert_eq!(eight.parts_len(), 8);
        assert!(!eight.parts.spilled());

        let ten = PathState::from_borrowed_path("/a/b/c/d/e/f/g/h/i/j");
        assert_eq!(ten.parts_len(), 10);
        assert!(ten.parts.spilled());
        assert_eq!(ten.all_rest().as_deref(), Some("a/b/c/d/e/f/g/h/i/j"));

        let owned = PathState::from_owned_path("plain".to_owned());
        assert!(matches!(owned.path, Cow::Owned(ref path) if path == "plain"));

        let cow = PathState::from_cow_path(Cow::Borrowed("plain"));
        assert!(matches!(cow.path, Cow::Borrowed("plain")));
    }

    #[test]
    fn raw_utf8_ranges_stay_on_char_boundaries() {
        let user = "\u{7528}\u{6237}";
        let emoji = "\u{1f600}";
        let e_accent = "\u{e9}";
        let path = format!("/{user}/{emoji}/{e_accent}/rest/");
        let mut state = PathState::from_borrowed_path(&path);

        assert_eq!(
            state.parts().collect::<Vec<_>>(),
            vec![user, emoji, e_accent, "rest"]
        );
        assert_eq!(state.pick(), Some(user));

        state.forward(user.len());
        assert_eq!(state.pick(), Some(emoji));

        state.forward(emoji.len());
        assert_eq!(state.pick(), Some(e_accent));
        assert_eq!(state.all_rest().as_deref(), Some("\u{e9}/rest/"));
    }

    #[test]
    fn decoded_utf8_parts_advance_by_bytes() {
        let user = "\u{7528}\u{6237}";
        let emoji = "\u{1f600}";
        let mut state =
            PathState::from_borrowed_path("/%E7%94%A8%E6%88%B7/%F0%9F%98%80/a%20b/rest");

        assert_eq!(
            state.parts().collect::<Vec<_>>(),
            vec![user, emoji, "a b", "rest"]
        );
        assert_eq!(state.pick(), Some(user));

        state.forward(user.len());
        assert_eq!(state.pick(), Some(emoji));

        state.forward(emoji.len());
        assert_eq!(state.pick(), Some("a b"));

        state.forward("a b".len());
        assert_eq!(state.pick(), Some("rest"));
    }

    #[test]
    fn encoded_separators_remain_segment_data() {
        for path in [
            "/%2freport_note/secret.txt",
            "/%2Freport_note/secret.txt",
            "/%5creport_note/secret.txt",
            "/%5Creport_note/secret.txt",
            "/report_note%2fsecret.txt",
            "/report_note%5csecret.txt",
        ] {
            assert!(
                PathState::from_borrowed_path(path).is_valid_path(),
                "{path}"
            );
        }
    }

    #[test]
    fn normalizes_dot_segments_after_decoding() {
        for path in [
            "/./report_note/secret.txt",
            "/%2e/report_note/secret.txt",
            "/%2E/report_note/secret.txt",
            "/public/../report_note/secret.txt",
            "/public/%2e%2e/report_note/secret.txt",
            "/public/%2E%2E/report_note/secret.txt",
        ] {
            let state = PathState::from_borrowed_path(path);
            assert!(state.is_valid_path(), "{path}");
            assert_eq!(
                state.parts().collect::<Vec<_>>(),
                vec!["report_note", "secret.txt"],
                "{path}"
            );
        }
    }

    #[test]
    fn rejects_segments_discarded_by_downstream_normalization() {
        for path in [
            "/%00/report_note/secret.txt",
            "/ignored%00segment/report_note/secret.txt",
            "/%00/../report_note/secret.txt",
            "/report_note/secret.txt%00",
            "/\0/report_note/secret.txt",
        ] {
            assert!(
                !PathState::from_borrowed_path(path).is_valid_path(),
                "{path}"
            );
        }
        for part in [
            "C:",
            "C%3a",
            "CON",
            "%43%4f%4e",
            "NUL.txt",
            "pRn",
            "AUX",
            "COM1",
            "LPT9",
        ] {
            let path = format!("/{part}/report_note/secret.txt");
            let state = PathState::from_borrowed_path(&path);
            assert!(state.is_valid_path(), "{path}");
        }
    }

    #[test]
    fn unambiguous_paths_keep_url_normalization() {
        use super::super::{decode_url_path, normalize_url_path};

        // Exercise every transformation that downstream path normalization
        // performs, including components removed by a later parent segment.
        for prefix in [
            "",
            "public/..",
            ".",
            "%2e",
            "%2E%2E",
            "%00",
            "x%00y",
            "C:",
            "CON.txt",
            "COM1",
            "%2f",
            "%5c",
            "%00/..",
            "CON/..",
            "a//..",
            "CONSOLE",
            "COM10",
        ] {
            for suffix in ["/report_note/secret.txt", "/report_note/secret.txt/"] {
                let path = format!("/{prefix}{suffix}");
                let state = PathState::from_borrowed_path(&path);
                if state.is_valid_path()
                    && !path
                        .split('/')
                        .any(|part| decode_url_path(part).contains('/'))
                {
                    assert_eq!(
                        state.all_rest().unwrap_or_default(),
                        normalize_url_path(&decode_url_path(&path)),
                        "{path}"
                    );
                }
            }
        }
    }

    #[test]
    fn unambiguous_component_combinations_keep_url_normalization() {
        use super::super::{decode_url_path, normalize_url_path};

        // Combine components in different positions so parent references, empty
        // paths, UTF-8 byte ranges, and invalid components cannot mask each other.
        let components = [
            "",
            "a",
            "report_note",
            ".",
            "..",
            "%2e",
            "%2e%2E",
            "%00",
            "a%00b",
            "%2f",
            "%5C",
            "%252f",
            "C:",
            "CON.txt",
            "COM10",
            "%E7%94%A8%E6%88%B7",
        ];
        for first in components {
            for second in components {
                for third in components {
                    for trailing in ["", "/"] {
                        let path = format!("/{first}/{second}/{third}{trailing}");
                        let state = PathState::from_borrowed_path(&path);
                        if state.is_valid_path()
                            && !path
                                .split('/')
                                .any(|part| decode_url_path(part).contains('/'))
                        {
                            let expected = normalize_url_path(&decode_url_path(&path));
                            let rest = state.all_rest().unwrap_or_default();
                            // The empty root has no captured tail, even when the
                            // URI ends with '/'. Nonempty tails preserve it.
                            if state.is_ended() {
                                assert!(expected.is_empty() || expected == "/", "{path}");
                            } else {
                                assert_eq!(rest, expected, "{path}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn preserves_non_structural_percent_decoding() {
        for (path, expected) in [
            ("/%2eenv", ".env"),
            ("/v1%2e2", "v1.2"),
            ("/hello%20world", "hello world"),
            ("/%252f", "%2f"),
        ] {
            let state = PathState::from_borrowed_path(path);
            assert!(state.is_valid_path(), "{path}");
            assert_eq!(state.parts().collect::<Vec<_>>(), vec![expected], "{path}");
        }
    }

    #[test]
    fn equality_uses_decoded_parts_not_internal_storage() {
        let user = "\u{7528}\u{6237}";
        assert_eq!(
            PathState::from_borrowed_path(user),
            PathState::from_owned_path(format!("/{user}"))
        );
        assert_eq!(
            PathState::from_borrowed_path(user),
            PathState::from_borrowed_path("%E7%94%A8%E6%88%B7")
        );
    }

    #[test]
    fn normalize_request_path_matches_router_segment_semantics() {
        use super::normalize_request_path;

        assert!(matches!(
            normalize_request_path("/api/v1/.well-known/jwks.json"),
            Some(Cow::Borrowed("/api/v1/.well-known/jwks.json"))
        ));
        assert_eq!(normalize_request_path("/").as_deref(), Some("/"));
        assert_eq!(normalize_request_path("///").as_deref(), Some("/"));
        assert_eq!(normalize_request_path("*").as_deref(), Some("*"));
        assert_eq!(
            normalize_request_path("/public/%2e%2e/admin/users").as_deref(),
            Some("/admin/users")
        );
        assert_eq!(
            normalize_request_path("//admin///").as_deref(),
            Some("/admin")
        );
        assert_eq!(
            normalize_request_path("/%61%64%6d%69%6e").as_deref(),
            Some("/admin")
        );
        // Intra-segment `%2F` stays a single segment rather than becoming `/public/...`,
        // and must remain distinct from double-encoded `%252F` (`"a%2Fb"` vs `"a/b"`).
        assert_eq!(
            normalize_request_path("/public%2F..%2Fadmin").as_deref(),
            Some("/public%2F..%2Fadmin")
        );
        assert_eq!(
            normalize_request_path("/files/a%2Fb").as_deref(),
            Some("/files/a%2Fb")
        );
        assert_eq!(
            normalize_request_path("/files/a%252Fb").as_deref(),
            Some("/files/a%252Fb")
        );
        assert_eq!(
            normalize_request_path("/files/a%3Fb%23c").as_deref(),
            Some("/files/a%3Fb%23c")
        );
        assert_eq!(normalize_request_path("/foo\\bar"), None);
        assert_eq!(normalize_request_path("/foo%00bar"), None);
        assert_eq!(normalize_request_path("/%ff"), None);
    }
}
