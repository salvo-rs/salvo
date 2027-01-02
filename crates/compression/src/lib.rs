#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(test, allow(clippy::unwrap_used))]

//! Compression middleware for the Salvo web framework.
//!
//! This middleware automatically compresses HTTP responses using various algorithms,
//! reducing bandwidth usage and improving load times for clients.
//! Responses with status `206 Partial Content` or a `Content-Range` header are
//! preserved because their byte offsets refer to the original representation.
//! Strong ETags are weakened when compression changes the representation bytes.
//! Requests and responses with `Cache-Control: no-transform` are preserved,
//! including when this middleware wraps a proxy forwarding an origin response.
//!
//! # Supported Algorithms
//!
//! | Algorithm | Feature | Content-Encoding |
//! |-----------|---------|------------------|
//! | Gzip | `gzip` | `gzip` |
//! | Brotli | `brotli` | `br` |
//! | Deflate | `deflate` | `deflate` |
//! | Zstd | `zstd` | `zstd` |
//!
//! # Example
//!
//! ```no_run
//! use salvo_compression::{Compression, CompressionLevel};
//! use salvo_core::prelude::*;
//!
//! #[handler]
//! async fn hello() -> &'static str {
//!     "hello"
//! }
//!
//! let compression = Compression::new()
//!     .enable_gzip(CompressionLevel::Default)
//!     .min_length(1024); // Only compress responses > 1KB
//!
//! let _router = Router::new().hoop(compression).get(hello);
//! ```
//!
//! # Algorithm Negotiation
//!
//! The middleware negotiates the compression algorithm based on the client's
//! `Accept-Encoding` header. By default, it respects the client's preference order.
//! Use `force_priority(true)` to use the server's configured priority instead.
//!
//! # Compression Levels
//!
//! - [`CompressionLevel::Fastest`]: Fastest compression, larger output
//! - [`CompressionLevel::Default`]: Balanced compression (recommended)
//! - [`CompressionLevel::Minsize`]: Best compression, slower
//! - `CompressionLevel::Precise(u32)`: Fine-grained control
//!
//! # Default Content Types
//!
//! By default, the middleware compresses:
//! - `text/*` (HTML, CSS, plain text, etc.)
//! - `application/javascript`
//! - `application/json`
//! - `application/xml`, `application/rss+xml`
//! - `application/wasm`
//! - `image/svg+xml`
//!
//! Use `.content_types()` to customize which MIME types are compressed.
//!
//! # Minimum Length
//!
//! Small responses may not benefit from compression. Use `.min_length(bytes)`
//! to skip compression for responses smaller than the specified size.
//! This is an optimization, not permission to send an explicitly rejected
//! identity representation. If identity is forbidden, eligible small bodies
//! are encoded; when no acceptable representation can be supplied the response
//! is `406 Not Acceptable`. Transformed digest fields are removed, including
//! their trailer declarations, because they describe different bytes.
//!
//! Read more: <https://salvo.rs>

use std::borrow::Cow;
use std::fmt::{self, Display, Formatter};
use std::str::FromStr;
use std::sync::LazyLock;

use indexmap::IndexMap;
use salvo_core::http::body::ResBody;
use salvo_core::http::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, COOKIE, ETAG, HeaderValue, SET_COOKIE,
};
use salvo_core::http::headers::{ContentLength, HeaderMapExt};
use salvo_core::http::{self, Method, Mime, StatusCode, append_vary_header, mime};
use salvo_core::{Depot, FlowCtrl, Handler, Request, Response, async_trait};

mod encoder;
mod stream;
use encoder::Encoder;
use stream::EncodeStream;

/// Level of compression data should be compressed with.
#[non_exhaustive]
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub enum CompressionLevel {
    /// Fastest quality of compression, usually produces a bigger size.
    Fastest,
    /// Best quality of compression, usually produces the smallest size.
    Minsize,
    /// Default quality of compression defined by the selected compression algorithm.
    #[default]
    Default,
    /// Precise quality based on the underlying compression algorithms'
    /// qualities. The interpretation of this depends on the algorithm chosen
    /// and the specific implementation backing it.
    /// Qualities are implicitly clamped to the algorithm's maximum.
    Precise(u32),
}

/// CompressionAlgo
#[derive(Eq, PartialEq, Clone, Copy, Debug, Hash)]
#[non_exhaustive]
pub enum CompressionAlgo {
    /// Compress use Brotli algo.
    #[cfg(feature = "brotli")]
    #[cfg_attr(docsrs, doc(cfg(feature = "brotli")))]
    Brotli,

    /// Compress use Deflate algo.
    #[cfg(feature = "deflate")]
    #[cfg_attr(docsrs, doc(cfg(feature = "deflate")))]
    Deflate,

    /// Compress use Gzip algo.
    #[cfg(feature = "gzip")]
    #[cfg_attr(docsrs, doc(cfg(feature = "gzip")))]
    Gzip,

    /// Compress use Zstd algo.
    #[cfg(feature = "zstd")]
    #[cfg_attr(docsrs, doc(cfg(feature = "zstd")))]
    Zstd,
}

impl FromStr for CompressionAlgo {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            #[cfg(feature = "brotli")]
            "br" => Ok(Self::Brotli),
            #[cfg(feature = "brotli")]
            "brotli" => Ok(Self::Brotli),

            #[cfg(feature = "deflate")]
            "deflate" => Ok(Self::Deflate),

            #[cfg(feature = "gzip")]
            "gzip" => Ok(Self::Gzip),

            #[cfg(feature = "zstd")]
            "zstd" => Ok(Self::Zstd),
            _ => Err(format!("unknown compression algorithm: {s}")),
        }
    }
}

impl Display for CompressionAlgo {
    #[allow(unreachable_patterns)]
    #[allow(unused_variables)]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "brotli")]
            Self::Brotli => write!(f, "br"),
            #[cfg(feature = "deflate")]
            Self::Deflate => write!(f, "deflate"),
            #[cfg(feature = "gzip")]
            Self::Gzip => write!(f, "gzip"),
            #[cfg(feature = "zstd")]
            Self::Zstd => write!(f, "zstd"),
            _ => unreachable!(),
        }
    }
}

impl From<CompressionAlgo> for HeaderValue {
    #[inline]
    fn from(algo: CompressionAlgo) -> Self {
        match algo {
            #[cfg(feature = "brotli")]
            CompressionAlgo::Brotli => Self::from_static("br"),
            #[cfg(feature = "deflate")]
            CompressionAlgo::Deflate => Self::from_static("deflate"),
            #[cfg(feature = "gzip")]
            CompressionAlgo::Gzip => Self::from_static("gzip"),
            #[cfg(feature = "zstd")]
            CompressionAlgo::Zstd => Self::from_static("zstd"),
        }
    }
}

/// Compression
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Compression {
    /// Compression algorithms to use.
    pub algos: IndexMap<CompressionAlgo, CompressionLevel>,
    /// Content types to compress.
    pub content_types: Vec<Mime>,
    /// Minimum body size to compress; bodies smaller than this value are not compressed.
    ///
    /// This threshold only applies to bodies whose length is known up front
    /// (in-memory `Once`/`Chunks` bodies). Streaming bodies (`Hyper`/`Stream`)
    /// have no known length and are always compressed regardless of
    /// `min_length`, so a tiny streamed body can still end up larger after
    /// adding `Content-Encoding` and framing overhead.
    pub min_length: usize,
    /// Ignore the client's algorithm order in `Accept-Encoding` and always use the server's
    /// configured priority.
    pub force_priority: bool,
    /// Skip compressing sensitive or credentialed responses (`Set-Cookie`,
    /// `Cache-Control: private`, or responses to `Cookie`/`Authorization` requests
    /// without `Cache-Control: public`) to mitigate BREACH / CRIME compression
    /// length side-channel attacks.
    pub skip_sensitive: bool,
}

static DEFAULT_CONTENT_TYPES: LazyLock<Vec<Mime>> = LazyLock::new(|| {
    vec![
        mime::TEXT_STAR,
        mime::APPLICATION_JAVASCRIPT,
        mime::APPLICATION_JSON,
        mime::IMAGE_SVG,
        "application/wasm".parse().expect("invalid mime type"),
        "application/xml".parse().expect("invalid mime type"),
        "application/rss+xml".parse().expect("invalid mime type"),
    ]
});

impl Default for Compression {
    fn default() -> Self {
        #[allow(unused_mut)]
        let mut algos = IndexMap::new();
        #[cfg(feature = "zstd")]
        algos.insert(CompressionAlgo::Zstd, CompressionLevel::Default);
        #[cfg(feature = "gzip")]
        algos.insert(CompressionAlgo::Gzip, CompressionLevel::Default);
        #[cfg(feature = "deflate")]
        algos.insert(CompressionAlgo::Deflate, CompressionLevel::Default);
        #[cfg(feature = "brotli")]
        algos.insert(CompressionAlgo::Brotli, CompressionLevel::Default);
        Self {
            algos,
            content_types: DEFAULT_CONTENT_TYPES.clone(),
            min_length: 1024,
            force_priority: false,
            skip_sensitive: false,
        }
    }
}

impl Compression {
    /// Create a new `Compression`.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Default::default()
    }

    /// Remove all compression algorithms.
    #[inline]
    #[must_use]
    pub fn disable_all(mut self) -> Self {
        self.algos.clear();
        self
    }

    /// Sets `Compression` with algos.
    #[cfg(feature = "gzip")]
    #[cfg_attr(docsrs, doc(cfg(feature = "gzip")))]
    #[inline]
    #[must_use]
    pub fn enable_gzip(mut self, level: CompressionLevel) -> Self {
        self.algos.insert(CompressionAlgo::Gzip, level);
        self
    }
    /// Disable gzip compression.
    #[cfg(feature = "gzip")]
    #[cfg_attr(docsrs, doc(cfg(feature = "gzip")))]
    #[inline]
    #[must_use]
    pub fn disable_gzip(mut self) -> Self {
        self.algos.shift_remove(&CompressionAlgo::Gzip);
        self
    }
    /// Enable zstd compression.
    #[cfg(feature = "zstd")]
    #[cfg_attr(docsrs, doc(cfg(feature = "zstd")))]
    #[inline]
    #[must_use]
    pub fn enable_zstd(mut self, level: CompressionLevel) -> Self {
        self.algos.insert(CompressionAlgo::Zstd, level);
        self
    }
    /// Disable zstd compression.
    #[cfg(feature = "zstd")]
    #[cfg_attr(docsrs, doc(cfg(feature = "zstd")))]
    #[inline]
    #[must_use]
    pub fn disable_zstd(mut self) -> Self {
        self.algos.shift_remove(&CompressionAlgo::Zstd);
        self
    }
    /// Enable brotli compression.
    #[cfg(feature = "brotli")]
    #[cfg_attr(docsrs, doc(cfg(feature = "brotli")))]
    #[inline]
    #[must_use]
    pub fn enable_brotli(mut self, level: CompressionLevel) -> Self {
        self.algos.insert(CompressionAlgo::Brotli, level);
        self
    }
    /// Disable brotli compression.
    #[cfg(feature = "brotli")]
    #[cfg_attr(docsrs, doc(cfg(feature = "brotli")))]
    #[inline]
    #[must_use]
    pub fn disable_brotli(mut self) -> Self {
        self.algos.shift_remove(&CompressionAlgo::Brotli);
        self
    }

    /// Enable deflate compression.
    #[cfg(feature = "deflate")]
    #[cfg_attr(docsrs, doc(cfg(feature = "deflate")))]
    #[inline]
    #[must_use]
    pub fn enable_deflate(mut self, level: CompressionLevel) -> Self {
        self.algos.insert(CompressionAlgo::Deflate, level);
        self
    }

    /// Disable deflate compression.
    #[cfg(feature = "deflate")]
    #[cfg_attr(docsrs, doc(cfg(feature = "deflate")))]
    #[inline]
    #[must_use]
    pub fn disable_deflate(mut self) -> Self {
        self.algos.shift_remove(&CompressionAlgo::Deflate);
        self
    }

    /// Sets minimum compression size, if body is less than this value, no compression.
    /// Default is 1kb.
    ///
    /// Streaming bodies with an explicit `Content-Length` also respect this threshold. Streaming
    /// bodies with an unknown length are always compressed.
    #[inline]
    #[must_use]
    pub fn min_length(mut self, size: usize) -> Self {
        self.min_length = size;
        self
    }
    /// Sets `Compression` with force_priority.
    #[inline]
    #[must_use]
    pub fn force_priority(mut self, force_priority: bool) -> Self {
        self.force_priority = force_priority;
        self
    }

    /// Sets `Compression` with content types list.
    #[inline]
    #[must_use]
    pub fn content_types(mut self, content_types: &[Mime]) -> Self {
        self.content_types = content_types.to_vec();
        self
    }

    /// Skip compressing sensitive or credentialed responses to mitigate
    /// BREACH / CRIME compression length side-channel attacks.
    ///
    /// When enabled (`true`), responses are left uncompressed (`identity`) if:
    /// - the response sets any cookie (`Set-Cookie`),
    /// - the response carries `Cache-Control: private`, or
    /// - the request carried ambient credentials (`Cookie` or `Authorization`) and the response is
    ///   not explicitly marked `Cache-Control: public`.
    #[inline]
    #[must_use]
    pub fn skip_sensitive(mut self, skip_sensitive: bool) -> Self {
        self.skip_sensitive = skip_sensitive;
        self
    }

    fn content_length_is_below_minimum(&self, res: &Response) -> bool {
        if self.min_length == 0 {
            return false;
        }
        let Some(ContentLength(length)) = res.headers().typed_get::<ContentLength>() else {
            return false;
        };
        match u64::try_from(self.min_length) {
            Ok(min_length) => length < min_length,
            Err(_) => true,
        }
    }

    fn negotiate(
        &self,
        req: &Request,
        res: &mut Response,
    ) -> Option<(CompressionAlgo, CompressionLevel)> {
        if self.algos.is_empty() {
            return None;
        }
        if !self.content_types.is_empty() {
            let content_type = res
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if content_type.is_empty() {
                return None;
            }
            if let Ok(content_type) = content_type.parse::<Mime>() {
                // Exclude `text/event-stream` from `text/*` wildcards so Server-Sent
                // Events are not buffered by codecs unless explicitly configured.
                if !self.content_types.iter().any(|citem| {
                    citem.type_() == content_type.type_()
                        && ((citem.subtype() == "*"
                            && !(content_type.type_() == mime::TEXT
                                && content_type.subtype() == mime::EVENT_STREAM))
                            || citem.subtype() == content_type.subtype())
                }) {
                    return None;
                }
            } else {
                return None;
            }
        }
        // Identity is also a negotiated representation. Mark it before looking
        // at the request's preferences so caches do not reuse it across encodings.
        append_vary_header(res.headers_mut(), "accept-encoding");
        self.negotiate_encoding(req)
    }

    fn negotiate_encoding(&self, req: &Request) -> Option<(CompressionAlgo, CompressionLevel)> {
        // List-valued fields can be split across multiple field lines. Keep
        // the single-field path borrowed and combine all preferences before
        // sorting, rather than negotiating from only the first field.
        let mut header = Cow::Borrowed("");
        for value in req
            .headers()
            .get_all(ACCEPT_ENCODING)
            .iter()
            .filter_map(|value| value.to_str().ok())
        {
            if header.is_empty() {
                header = Cow::Borrowed(value);
            } else {
                let combined = header.to_mut();
                combined.push(',');
                combined.push_str(value);
            }
        }

        let accept_list = http::parse_accept_encoding_with_quality(&header);

        // Encoding preferences are sorted by descending q-value, so the
        // first wildcard token is also the one with the highest q. Mirror the
        // original `.find(...)` semantics rather than overwriting `wildcard_q`
        // on every iteration — see https://github.com/salvo-rs/salvo/pull/1489
        // for the multi-wildcard regression this guards against.
        let wildcard_q: Option<u16> = accept_list
            .iter()
            .find(|(name, _)| name == "*")
            .map(|(_, q)| *q);

        // Parse each non-wildcard `Accept-Encoding` entry once, dropping tokens
        // that do not name a known compression algorithm. The lookups below
        // (`is_accepted` / `is_rejected` / client-preference) then never have
        // to call `.parse::<CompressionAlgo>()` again. Entries keep the order
        // produced by the parser (descending q-value).
        let parsed: smallvec::SmallVec<(CompressionAlgo, u16), 4> = accept_list
            .iter()
            .filter(|(name, _)| name != "*")
            .filter_map(|(name, q)| name.parse::<CompressionAlgo>().ok().map(|algo| (algo, *q)))
            .collect();

        let is_accepted =
            |algo: &CompressionAlgo| -> bool { parsed.iter().any(|(a, q)| a == algo && *q > 0) };
        let is_rejected =
            |algo: &CompressionAlgo| -> bool { parsed.iter().any(|(a, q)| a == algo && *q == 0) };

        if self.force_priority {
            // Server preference: pick the highest-priority server algo the client accepts.
            self.algos
                .iter()
                .find(|(algo, _)| {
                    !is_rejected(algo) && (is_accepted(algo) || wildcard_q.is_some_and(|q| q > 0))
                })
                .map(|(algo, level)| (*algo, *level))
        } else {
            // Compare explicitly listed algorithms with those accepted by `*`.
            // A wildcard only matches algorithms not explicitly listed, even
            // when the explicit quality is lower than the wildcard's quality.
            let explicit = parsed
                .iter()
                .filter(|(_, q)| *q > 0)
                .find_map(|(algo, q)| self.algos.get(algo).map(|level| (*algo, *level, *q)));
            let wildcard = wildcard_q.filter(|q| *q > 0).and_then(|q| {
                self.algos
                    .iter()
                    .find(|(algo, _)| !parsed.iter().any(|(listed, _)| listed == *algo))
                    .map(|(algo, level)| (*algo, *level, q))
            });
            // Preserve the explicit client order on equal qualities, and the
            // server order among algorithms covered only by the wildcard.
            let selected = match (explicit, wildcard) {
                (Some(explicit), Some(wildcard)) if wildcard.2 > explicit.2 => Some(wildcard),
                (Some(explicit), _) => Some(explicit),
                (None, wildcard) => wildcard,
            };
            // An explicitly preferred identity representation must participate in
            // client-priority negotiation too. Preserve codec preference on ties.
            let identity_q = accept_list
                .iter()
                .find(|(name, _)| name == "identity")
                .map(|(_, q)| *q);
            selected
                .filter(|(_, _, q)| identity_q.is_none_or(|identity| identity <= *q))
                .map(|(algo, level, _)| (algo, level))
        }
    }
}

impl Compression {
    fn compress_response(&self, req: &Request, res: &mut Response, ceased: bool, finalized: bool) {
        // Informational, 204 and 205 responses have no representation body to
        // negotiate. In particular identity;q=0 must not turn them into 406.
        if res.status_code.is_some_and(|status| {
            status.is_informational()
                || matches!(status, StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT)
        }) {
            return;
        }
        // Even an identity response below the size threshold (or protected by
        // no-transform/range) can become encoded or 406 when identity is rejected.
        // Mark that dependency before any identity-preserving early return.
        if !ceased
            && !res.headers().contains_key(CONTENT_ENCODING)
            && res.status_code != Some(StatusCode::NOT_MODIFIED)
        {
            append_vary_header(res.headers_mut(), "accept-encoding");
        }
        // A range describes bytes of the selected representation. Re-encoding its
        // body would invalidate those offsets, including representation headers
        // synthesized for HEAD. Leave the body and headers together untouched.
        if ceased
            || no_transform(req.headers())
            || no_transform(res.headers())
            || (self.skip_sensitive && is_sensitive_exchange(req, res))
            || res.headers().contains_key(CONTENT_ENCODING)
            || res.headers().contains_key(CONTENT_RANGE)
            || res.status_code == Some(StatusCode::PARTIAL_CONTENT)
        {
            if !ceased
                && !res.headers().contains_key(CONTENT_ENCODING)
                && !matches!(
                    res.status_code,
                    Some(
                        StatusCode::SWITCHING_PROTOCOLS
                            | StatusCode::NO_CONTENT
                            | StatusCode::NOT_MODIFIED
                    )
                )
                && !identity_acceptable(req)
            {
                self.reject_encoding(res, finalized);
            }
            return;
        }

        if let Some(StatusCode::SWITCHING_PROTOCOLS | StatusCode::NO_CONTENT) = res.status_code {
            return;
        }

        let force_encoding = !identity_acceptable(req);
        if force_encoding
            && res.status_code != Some(StatusCode::NOT_MODIFIED)
            && self.negotiate(req, res).is_none()
        {
            self.reject_encoding(res, finalized);
            return;
        }

        if res.status_code == Some(StatusCode::NOT_MODIFIED) {
            // A 304 can update a previously compressed cache entry even though
            // it has no body or content type to negotiate here. Do not upgrade
            // that entry's weak validator back to the original strong one.
            let encoding = if res.headers().contains_key(CONTENT_TYPE) {
                self.negotiate(req, res)
            } else {
                self.negotiate_encoding(req)
            };
            if encoding.is_some() && (force_encoding || !self.content_length_is_below_minimum(res))
            {
                weaken_etag(res);
                strip_digests(res.headers_mut());
            }
            append_vary_header(res.headers_mut(), "accept-encoding");
            return;
        }

        match res.take_body() {
            ResBody::None => {
                // A HEAD-aware handler can intentionally omit the body before this middleware
                // runs. Preserve the representation headers that the equivalent GET response
                // would receive when its uncompressed length is known.
                if req.method() != Method::HEAD {
                    return;
                }
                if !force_encoding && res.headers().typed_get::<ContentLength>().is_none() {
                    return;
                }
                if !force_encoding && self.content_length_is_below_minimum(res) {
                    return;
                }
                if let Some((algo, _level)) = self.negotiate(req, res) {
                    res.headers_mut().insert(CONTENT_ENCODING, algo.into());
                } else {
                    return;
                }
            }
            ResBody::Once(bytes) => {
                if !force_encoding && self.min_length > 0 && bytes.len() < self.min_length {
                    res.body(ResBody::Once(bytes));
                    return;
                }
                if let Some((algo, level)) = self.negotiate(req, res) {
                    let size_hint = Some(bytes.len() as u64);
                    res.stream(EncodeStream::with_size_hint(
                        algo,
                        level,
                        Some(bytes),
                        size_hint,
                    ));
                    res.headers_mut().insert(CONTENT_ENCODING, algo.into());
                } else {
                    res.body(ResBody::Once(bytes));
                    return;
                }
            }
            ResBody::Chunks(chunks) => {
                let len: usize = chunks.iter().map(|c| c.len()).sum();
                if !force_encoding && self.min_length > 0 && len < self.min_length {
                    res.body(ResBody::Chunks(chunks));
                    return;
                }
                if let Some((algo, level)) = self.negotiate(req, res) {
                    res.stream(EncodeStream::with_size_hint(
                        algo,
                        level,
                        chunks,
                        Some(len as u64),
                    ));
                    res.headers_mut().insert(CONTENT_ENCODING, algo.into());
                } else {
                    res.body(ResBody::Chunks(chunks));
                    return;
                }
            }
            ResBody::Hyper(body) => {
                if !force_encoding && self.content_length_is_below_minimum(res) {
                    res.body(ResBody::Hyper(body));
                    return;
                }
                let size_hint = res.headers().typed_get::<ContentLength>().map(|cl| cl.0);
                if let Some((algo, level)) = self.negotiate(req, res) {
                    res.stream(EncodeStream::with_size_hint(algo, level, body, size_hint));
                    res.headers_mut().insert(CONTENT_ENCODING, algo.into());
                } else {
                    res.body(ResBody::Hyper(body));
                    return;
                }
            }
            ResBody::Stream(body) => {
                let body = body.into_inner();
                if !force_encoding && self.content_length_is_below_minimum(res) {
                    res.body(ResBody::stream(body));
                    return;
                }
                let size_hint = res.headers().typed_get::<ContentLength>().map(|cl| cl.0);
                if let Some((algo, level)) = self.negotiate(req, res) {
                    res.stream(EncodeStream::with_size_hint(algo, level, body, size_hint));
                    res.headers_mut().insert(CONTENT_ENCODING, algo.into());
                } else {
                    res.body(ResBody::stream(body));
                    return;
                }
            }
            body @ (ResBody::Boxed(_) | ResBody::Channel(_) | ResBody::Observed(_)) => {
                let size_hint = body
                    .size()
                    .or_else(|| res.headers().typed_get::<ContentLength>().map(|cl| cl.0));
                if !force_encoding
                    && self.min_length > 0
                    && size_hint.is_some_and(|len| len < self.min_length as u64)
                {
                    res.body(body);
                    return;
                }
                if let Some((algo, level)) = self.negotiate(req, res) {
                    res.stream(EncodeStream::with_size_hint(algo, level, body, size_hint));
                    res.headers_mut().insert(CONTENT_ENCODING, algo.into());
                } else {
                    res.body(body);
                    return;
                }
            }
            body => {
                res.body(body);
                return;
            }
        }
        res.headers_mut().remove(CONTENT_LENGTH);
        strip_digests(res.headers_mut());
        weaken_etag(res);
    }

    fn defer_compression(&self, res: &mut Response) {
        let compression = self.clone();
        res.after_response_hook(move |req, res| {
            // A catcher may deliberately leave an error bodyless. HEAD can also
            // reach this stage without rendering an error representation.
            if res.body.is_none() || res.body.is_error() {
                return;
            }
            compression.compress_response(req, res, false, true);
        });
    }

    fn reject_encoding(&self, res: &mut Response, finalized: bool) {
        strip_digests(res.headers_mut());
        res.render(salvo_core::http::StatusError::not_acceptable());
        append_vary_header(res.headers_mut(), "accept-encoding");
        if finalized {
            // The catcher already ran. Do not recursively render another error
            // page using the identity representation the client prohibited.
            res.body(ResBody::None);
            for name in [
                CONTENT_LENGTH,
                CONTENT_TYPE,
                CONTENT_ENCODING,
                CONTENT_RANGE,
                ETAG,
            ] {
                res.headers_mut().remove(name);
            }
        } else {
            self.defer_compression(res);
        }
    }
}

#[async_trait]
impl Handler for Compression {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        ctrl.call_next(req, depot, res).await;
        if !ctrl.is_ceased()
            && (res.body.is_error()
                || (res.body.is_none()
                    && res.status_code.is_some_and(|status| {
                        status.is_client_error() || status.is_server_error()
                    })))
        {
            self.defer_compression(res);
        } else {
            self.compress_response(req, res, ctrl.is_ceased(), false);
        }
    }
}

fn identity_acceptable(req: &Request) -> bool {
    let mut preferences = Vec::new();
    for value in req.headers().get_all(ACCEPT_ENCODING) {
        if let Ok(value) = value.to_str() {
            preferences.extend(http::parse_accept_encoding_with_quality(value));
        }
    }
    let quality = |name| {
        preferences
            .iter()
            .filter(|(coding, _)| coding == name)
            .map(|(_, quality)| *quality)
            .max()
    };
    quality("identity").map_or(quality("*") != Some(0), |quality| quality > 0)
}

fn strip_digests(headers: &mut http::HeaderMap) {
    const DIGESTS: [&str; 4] = ["content-digest", "repr-digest", "content-md5", "digest"];
    for name in DIGESTS {
        headers.remove(name);
    }
    let names: Vec<_> = headers
        .get_all("trailer")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|name| {
            !DIGESTS
                .iter()
                .any(|digest| name.eq_ignore_ascii_case(digest))
        })
        .filter(|name| !name.is_empty())
        .collect();
    let declaration = names.join(", ");
    headers.remove("trailer");
    if !declaration.is_empty()
        && let Ok(value) = HeaderValue::from_str(&declaration)
    {
        headers.insert("trailer", value);
    }
}

fn has_cache_control_directive(
    headers: &http::HeaderMap,
    target: &[u8],
    allow_parameter: bool,
) -> bool {
    headers.get_all(CACHE_CONTROL).iter().any(|value| {
        // Extension directive values can contain commas and escaped quotes.
        // Quoted strings also permit obs-text, so scan bytes rather than reject
        // an entire field value because an extension is not ASCII text.
        // Only a directive name outside a quoted value matches.
        let mut quoted = false;
        let mut escaped = false;
        value
            .as_bytes()
            .split(|&byte| {
                if escaped {
                    escaped = false;
                } else if quoted && byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = !quoted;
                } else if !quoted && byte == b',' {
                    return true;
                }
                false
            })
            .any(|mut directive| {
                // HTTP optional whitespace consists only of SP and HTAB.
                while matches!(directive.first(), Some(b' ' | b'\t')) {
                    directive = &directive[1..];
                }
                while matches!(directive.last(), Some(b' ' | b'\t')) {
                    directive = &directive[..directive.len() - 1];
                }
                if allow_parameter && let Some(eq) = directive.iter().position(|&b| b == b'=') {
                    let mut name = &directive[..eq];
                    while matches!(name.last(), Some(b' ' | b'\t')) {
                        name = &name[..name.len() - 1];
                    }
                    return name.eq_ignore_ascii_case(target);
                }
                directive.eq_ignore_ascii_case(target)
            })
    })
}

fn no_transform(headers: &http::HeaderMap) -> bool {
    has_cache_control_directive(headers, b"no-transform", false)
}

fn is_sensitive_exchange(req: &Request, res: &Response) -> bool {
    if res.headers().contains_key(SET_COOKIE)
        || has_cache_control_directive(res.headers(), b"private", true)
    {
        return true;
    }
    (req.headers().contains_key(COOKIE) || req.headers().contains_key(AUTHORIZATION))
        && !has_cache_control_directive(res.headers(), b"public", false)
}

fn weaken_etag(res: &mut Response) {
    // Compression preserves semantic equivalence, but not byte equality.
    // An encoded response must not authorize If-Range against the original
    // representation's strong validator.
    if let Some(etag) = res.headers_mut().get_mut(ETAG)
        && !etag.as_bytes().starts_with(b"W/")
    {
        let mut weak = Vec::with_capacity(etag.as_bytes().len() + 2);
        weak.extend_from_slice(b"W/");
        weak.extend_from_slice(etag.as_bytes());
        let sensitive = etag.is_sensitive();
        *etag = HeaderValue::from_bytes(&weak)
            .expect("prefixing a valid header value with W/ remains valid");
        etag.set_sensitive(sensitive);
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::header::VARY;
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};

    use super::*;

    #[cfg(all(feature = "gzip", feature = "brotli"))]
    #[tokio::test]
    async fn encoding_negotiation_preserves_three_decimal_quality_values() {
        #[handler]
        async fn hello(res: &mut Response) {
            res.render("a response whose representation is selected by Accept-Encoding");
        }
        let compression = Compression::new()
            .disable_all()
            .enable_gzip(CompressionLevel::Default)
            .enable_brotli(CompressionLevel::Default)
            .min_length(0);
        let service = Service::new(Router::with_hoop(compression).get(hello));
        for (accept, expected) in [
            ("gzip;q=0.001, identity;q=0", Some("gzip")),
            ("gzip;q=0.101, br;q=0.109", Some("br")),
            ("gzip;q=0.101, *;q=0.109", Some("br")),
            ("gzip;q=0.109, *;q=0.101", Some("gzip")),
            ("gzip;q=0, br;q=0", None),
            ("gzip;q=1, br;q=0.999", Some("gzip")),
        ] {
            let response = TestClient::get("http://localhost/")
                .add_header(ACCEPT_ENCODING, accept, true)
                .send(&service)
                .await;
            assert_eq!(
                response
                    .headers()
                    .get(CONTENT_ENCODING)
                    .map(|value| value.to_str().unwrap()),
                expected,
                "{accept}"
            );
        }
    }

    #[cfg(all(feature = "gzip", feature = "brotli"))]
    #[tokio::test]
    async fn repeated_accept_encoding_fields_match_the_combined_value() {
        #[handler]
        async fn hello(res: &mut Response) {
            res.render("a response whose representation is selected by Accept-Encoding");
        }
        let service = Service::new(Router::with_hoop(Compression::new().min_length(0)).get(hello));
        for (first, second, expected) in [
            ("gzip;q=0.2", "br;q=1", "br"),
            ("unknown", "gzip", "gzip"),
            ("", "gzip", "gzip"),
            ("gzip;q=0", "br", "br"),
        ] {
            let combined = TestClient::get("http://localhost/")
                .add_header(ACCEPT_ENCODING, format!("{first},{second}"), true)
                .send(&service)
                .await;
            let split = TestClient::get("http://localhost/")
                .add_header(ACCEPT_ENCODING, first, false)
                .add_header(ACCEPT_ENCODING, second, false)
                .send(&service)
                .await;
            assert_eq!(combined.headers().get(CONTENT_ENCODING).unwrap(), expected);
            assert_eq!(
                split.headers().get(CONTENT_ENCODING),
                combined.headers().get(CONTENT_ENCODING),
                "split fields {first:?} and {second:?} must preserve negotiation"
            );
        }
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn encoded_file_validators_cannot_resume_identity_bytes() {
        use salvo_core::fs::NamedFile;

        #[handler]
        async fn serve(req: &mut Request, res: &mut Response) {
            let file = NamedFile::builder(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
                .content_type(mime::TEXT_PLAIN)
                .preload_threshold(req.query::<u64>("preload").unwrap())
                .build()
                .await
                .unwrap();
            if req.method() == Method::HEAD {
                file.send_head(req.headers(), res).await;
            } else {
                file.send(req.headers(), res).await;
            }
        }
        let service = Service::new(Router::with_hoop(Compression::new().min_length(1)).goal(serve));
        for preload in [0, u64::MAX] {
            let url = format!("http://localhost/?preload={preload}");
            let identity = TestClient::get(&url).send(&service).await;
            let strong = identity.headers()[ETAG].to_str().unwrap();
            assert!(!strong.starts_with("W/"));
            let weak = format!("W/{strong}");
            for head in [false, true] {
                let request = if head {
                    TestClient::head(&url)
                } else {
                    TestClient::get(&url)
                };
                let response = request
                    .add_header(ACCEPT_ENCODING, "gzip", true)
                    .send(&service)
                    .await;
                assert_eq!(response.headers()[ETAG], weak);
                assert_eq!(response.headers()[CONTENT_ENCODING], "gzip");
            }
            let mut resumed = TestClient::get(&url)
                .add_header(ACCEPT_ENCODING, "gzip", true)
                .add_header("range", "bytes=20-", true)
                .add_header("if-range", &weak, true)
                .send(&service)
                .await;
            assert_eq!(resumed.status_code, Some(StatusCode::OK));
            assert!(!resumed.headers().contains_key(CONTENT_RANGE));
            assert_eq!(resumed.headers()[CONTENT_ENCODING], "gzip");
            assert_eq!(
                resumed.take_string().await.unwrap(),
                include_str!("../Cargo.toml")
            );

            let cached = TestClient::get(&url)
                .add_header(ACCEPT_ENCODING, "gzip", true)
                .add_header("if-none-match", &weak, true)
                .send(&service)
                .await;
            assert_eq!(cached.status_code, Some(StatusCode::NOT_MODIFIED));
            assert_eq!(cached.headers()[ETAG], weak);

            for encoding in ["identity", "gzip;q=0", "unsupported"] {
                let cached = TestClient::get(&url)
                    .add_header(ACCEPT_ENCODING, encoding, true)
                    .add_header("if-none-match", strong, true)
                    .send(&service)
                    .await;
                assert_eq!(cached.status_code, Some(StatusCode::NOT_MODIFIED));
                assert_eq!(cached.headers()[ETAG], strong);
            }
            let cached = TestClient::get(&url)
                .add_header("if-none-match", strong, true)
                .send(&service)
                .await;
            assert_eq!(cached.status_code, Some(StatusCode::NOT_MODIFIED));
            assert_eq!(cached.headers()[ETAG], strong);

            let partial = TestClient::get(&url)
                .add_header("range", "bytes=0-19", true)
                .add_header("if-range", strong, true)
                .send(&service)
                .await;
            assert_eq!(partial.status_code, Some(StatusCode::PARTIAL_CONTENT));
            assert_eq!(partial.headers()[ETAG], strong);
        }
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn existing_weak_etag_is_not_weakened_twice() {
        #[handler]
        async fn weak(res: &mut Response) {
            res.add_header(ETAG, "W/\"version\"", true).unwrap();
            res.render("hello");
        }
        let response = TestClient::get("http://localhost/")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(Router::with_hoop(Compression::new().min_length(1)).get(weak))
            .await;
        assert_eq!(response.headers()[CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[ETAG], "W/\"version\"");
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn not_modified_without_content_type_preserves_weak_cache_validation() {
        #[handler]
        async fn unchanged(req: &mut Request, res: &mut Response) {
            res.status_code(StatusCode::NOT_MODIFIED);
            res.add_header(ETAG, "\"version\"", true).unwrap();
            if req.query::<String>("kind").as_deref() == Some("small") {
                res.add_header(CONTENT_LENGTH, "1", true).unwrap();
            }
            if req.query::<String>("kind").as_deref() == Some("binary") {
                res.add_header(CONTENT_TYPE, "application/octet-stream", true)
                    .unwrap();
            }
        }
        let service = Service::new(Router::with_hoop(Compression::new()).goal(unchanged));
        let response = TestClient::get("http://localhost/")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .add_header("if-none-match", "W/\"version\"", true)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::NOT_MODIFIED));
        assert_eq!(response.headers()[ETAG], "W/\"version\"");
        assert_eq!(response.headers()[VARY], "accept-encoding");
        assert!(!response.headers().contains_key(CONTENT_ENCODING));
        for path in ["small", "binary"] {
            let response = TestClient::get(format!("http://localhost/?kind={path}"))
                .add_header(ACCEPT_ENCODING, "gzip", true)
                .send(&service)
                .await;
            assert_eq!(response.headers()[ETAG], "\"version\"");
        }
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn named_file_ranges_preserve_representation_bytes() {
        use salvo_core::fs::NamedFile;

        #[handler]
        async fn serve_file(req: &mut Request, res: &mut Response) {
            let file = NamedFile::builder(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
                .content_type(mime::TEXT_PLAIN)
                .preload_threshold(req.query::<u64>("preload").unwrap())
                .build()
                .await
                .unwrap();
            if req.method() == Method::HEAD {
                file.send_head(req.headers(), res).await;
            } else {
                file.send(req.headers(), res).await;
            }
        }

        let service =
            Service::new(Router::with_hoop(Compression::new().min_length(1)).goal(serve_file));
        let original = include_bytes!("../Cargo.toml");
        // Cover the preloaded and streaming NamedFile paths.
        for preload in [0, u64::MAX] {
            let url = format!("http://localhost/?preload={preload}");
            for (head, encoding) in [(false, "gzip"), (true, "identity"), (true, "gzip")] {
                let request = if head {
                    TestClient::head(&url)
                } else {
                    TestClient::get(&url)
                };
                let mut response = request
                    .add_header(ACCEPT_ENCODING, encoding, true)
                    .add_header("range", "bytes=16-79", true)
                    .send(&service)
                    .await;
                if head {
                    // HEAD ignores Range and describes the full representation.
                    assert_eq!(response.status_code, Some(StatusCode::OK));
                    assert!(!response.headers().contains_key(CONTENT_RANGE));
                    if encoding == "identity" {
                        assert_eq!(
                            response.headers()[CONTENT_LENGTH],
                            original.len().to_string()
                        );
                    } else {
                        // The compressed representation length is unknown without
                        // reading and compressing a body, which HEAD must not do.
                        assert!(!response.headers().contains_key(CONTENT_LENGTH));
                    }
                } else {
                    assert_eq!(response.status_code, Some(StatusCode::PARTIAL_CONTENT));
                    assert_eq!(
                        response.headers()[CONTENT_RANGE],
                        format!("bytes 16-79/{}", original.len())
                    );
                    assert_eq!(response.headers()[CONTENT_LENGTH], "64");
                }
                if head && encoding == "gzip" {
                    assert_eq!(response.headers()[CONTENT_ENCODING], "gzip");
                } else {
                    assert!(!response.headers().contains_key(CONTENT_ENCODING));
                }
                let bytes = response.take_bytes(None).await.unwrap();
                assert_eq!(&bytes[..], if head { &[][..] } else { &original[16..80] });
            }

            let mut full = TestClient::get(&url)
                .add_header(ACCEPT_ENCODING, "gzip", true)
                .send(&service)
                .await;
            assert_eq!(full.status_code, Some(StatusCode::OK));
            assert_eq!(full.headers()[CONTENT_ENCODING], "gzip");
            assert_eq!(full.take_string().await.unwrap().as_bytes(), original);
        }
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn partial_status_or_content_range_prevents_compression() {
        #[handler]
        async fn partial_response(req: &mut Request, res: &mut Response) {
            res.status_code(if req.query::<bool>("partial").unwrap() {
                StatusCode::PARTIAL_CONTENT
            } else {
                StatusCode::OK
            });
            if req.query::<bool>("range").unwrap() {
                res.add_header("content-range", "bytes 0-4/10", true)
                    .unwrap();
            }
            res.add_header(CONTENT_TYPE, "text/plain", true).unwrap();
            res.add_header(CONTENT_LENGTH, "5", true).unwrap();
            res.add_header(VARY, "origin", true).unwrap();
            if req.method() != Method::HEAD {
                res.render("hello");
            }
        }

        let service = Service::new(
            Router::with_hoop(Compression::new().min_length(1)).goal(partial_response),
        );
        for (partial, range) in [(true, false), (false, true)] {
            let url = format!("http://localhost/?partial={partial}&range={range}");
            for head in [false, true] {
                let request = if head {
                    TestClient::head(&url)
                } else {
                    TestClient::get(&url)
                };
                let mut response = request
                    .add_header(ACCEPT_ENCODING, "gzip", true)
                    .send(&service)
                    .await;
                assert!(!response.headers().contains_key(CONTENT_ENCODING));
                assert_eq!(response.headers()[CONTENT_LENGTH], "5");
                assert_eq!(response.headers()[VARY], "origin");
                assert_eq!(
                    response.take_bytes(None).await.unwrap().as_ref(),
                    if head { &b""[..] } else { &b"hello"[..] }
                );
            }
        }
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn existing_content_encoding_is_preserved() {
        #[handler]
        async fn encoded(req: &mut Request, res: &mut Response) {
            use std::io::Write;
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(b"hello").unwrap();
            let bytes = encoder.finish().unwrap();
            res.status_code(StatusCode::OK);
            res.add_header(CONTENT_TYPE, "text/plain", true).unwrap();
            res.add_header(CONTENT_ENCODING, "gzip", true).unwrap();
            res.add_header(CONTENT_LENGTH, bytes.len().to_string(), true)
                .unwrap();
            if req.method() != Method::HEAD {
                res.write_body(bytes).unwrap();
            }
        }

        let service =
            Service::new(Router::with_hoop(Compression::new().min_length(1)).goal(encoded));
        for head in [false, true] {
            let request = if head {
                TestClient::head("http://localhost/")
            } else {
                TestClient::get("http://localhost/")
            };
            let mut response = request
                .add_header(ACCEPT_ENCODING, "gzip", true)
                .send(&service)
                .await;
            assert_eq!(response.headers()[CONTENT_ENCODING], "gzip");
            assert!(response.headers().contains_key(CONTENT_LENGTH));
            assert!(!response.headers().contains_key(VARY));
            if head {
                assert!(response.take_bytes(None).await.unwrap().is_empty());
            } else {
                assert_eq!(response.take_string().await.unwrap(), "hello");
            }
        }
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn compression_preserves_trailers_after_final_data() {
        use std::io::Read;
        use std::pin::Pin;

        use salvo_core::http::HeaderMap;
        use salvo_core::http::body::{Body, BytesFrame, Frame};

        #[handler]
        async fn with_trailers(res: &mut Response) {
            res.add_header("content-type", "text/plain", true).unwrap();
            res.add_header("trailer", "x-checksum", true).unwrap();
            let mut trailers = HeaderMap::new();
            trailers.insert("x-checksum", "complete".parse().unwrap());
            let frames = vec![
                Ok::<_, std::io::Error>(BytesFrame::data(vec![b'a'; 32 * 1024])),
                Ok(BytesFrame(Frame::trailers(trailers))),
            ];
            res.stream(futures_util::stream::iter(frames));
        }

        let router = Router::with_hoop(super::Compression::new().min_length(1)).get(with_trailers);
        let mut response = TestClient::get("http://localhost/")
            .add_header("accept-encoding", "gzip", true)
            .send(router)
            .await;
        assert_eq!(response.headers()["content-encoding"], "gzip");
        assert_eq!(response.headers()["trailer"], "x-checksum");
        let mut body = response.take_body();
        let mut compressed = Vec::new();
        let mut trailers = None;
        while let Some(frame) =
            futures_util::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            match frame.unwrap().into_data() {
                Ok(data) => {
                    assert!(trailers.is_none());
                    compressed.extend_from_slice(&data);
                }
                Err(frame) => trailers = Some(frame.into_trailers().unwrap()),
            }
        }
        assert_eq!(trailers.unwrap()["x-checksum"], "complete");
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&compressed[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, vec![b'a'; 32 * 1024]);
    }

    #[handler]
    async fn hello() -> &'static str {
        "hello"
    }

    #[tokio::test]
    async fn test_gzip() {
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let mut res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        let content = res.take_string().await.unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn test_brotli() {
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let mut res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "br", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "br");
        let content = res.take_string().await.unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn test_deflate() {
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let mut res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "deflate", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "deflate");
        let content = res.take_string().await.unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn test_zstd() {
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let mut res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "zstd", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "zstd");
        let content = res.take_string().await.unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn test_min_length_not_compress() {
        let comp_handler = Compression::new().min_length(10);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn test_min_length_should_compress() {
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_some());
    }

    #[handler]
    async fn hello_html(res: &mut Response) {
        res.render(Text::Html("<html><body>hello</body></html>"));
    }
    #[tokio::test]
    async fn test_content_types_should_compress() {
        let comp_handler = Compression::new()
            .min_length(1)
            .content_types(&[mime::TEXT_HTML]);
        let router =
            Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello_html));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_some());
    }

    #[tokio::test]
    async fn test_content_types_not_compress() {
        let comp_handler = Compression::new()
            .min_length(1)
            .content_types(&[mime::APPLICATION_JSON]);
        let router =
            Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello_html));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn test_q_value_preference() {
        // Client prefers br (q=1.0) over gzip (q=0.5)
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let mut res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip;q=0.5, br;q=1.0", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "br");
        let content = res.take_string().await.unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn test_q_value_zero_rejects_algo() {
        // gzip is explicitly rejected (q=0), only br is acceptable
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let mut res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip;q=0, br", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "br");
        let content = res.take_string().await.unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn test_identity_only_no_compression() {
        // identity means no encoding; server must not compress
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "identity", true)
            .send(router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn test_wildcard_uses_server_algo() {
        // `*` means accept any encoding; server picks its preferred algo
        let comp_handler = Compression::new()
            .disable_all()
            .enable_gzip(CompressionLevel::Default)
            .min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "*", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
    }

    #[tokio::test]
    async fn test_wildcard_excludes_rejected_algo() {
        // `*` but gzip;q=0 — server must not use gzip, falls back to next algo
        let comp_handler = Compression::new()
            .disable_all()
            .enable_gzip(CompressionLevel::Default)
            .enable_brotli(CompressionLevel::Default)
            .min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "*, gzip;q=0", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "br");
    }

    #[tokio::test]
    async fn test_accept_encoding_is_case_insensitive() {
        // Content codings and the `q` parameter name are case-insensitive.
        let comp_handler = Compression::new()
            .disable_all()
            .enable_gzip(CompressionLevel::Default)
            .enable_brotli(CompressionLevel::Default)
            .min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));
        let service = Service::new(router);

        for (accept_encoding, expected) in [
            ("GZIP", "gzip"),
            ("gzip;Q=0, br", "br"),
            ("*, GZIP;q=0", "br"),
        ] {
            let res = TestClient::get("http://127.0.0.1:5801/hello")
                .add_header(ACCEPT_ENCODING, accept_encoding, true)
                .send(&service)
                .await;
            assert_eq!(
                res.headers()
                    .get(CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok()),
                Some(expected),
                "{accept_encoding}"
            );
        }
    }

    #[tokio::test]
    async fn test_multiple_wildcards_take_highest_q() {
        // When the client lists multiple wildcards, the effective q-value
        // is the highest one — matching the pre-refactor behaviour. With
        // `*;q=1, *;q=0` (q-sorted by `parse_accept_encoding`, so the q=1
        // wildcard comes first), wildcard compression must still be allowed.
        let comp_handler = Compression::new()
            .disable_all()
            .enable_gzip(CompressionLevel::Default)
            .min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "*;q=1, *;q=0", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
    }

    #[tokio::test]
    async fn test_single_content_encoding_header() {
        // Ensure only one Content-Encoding header is set (no duplicates via append)
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(router)
            .await;
        let count = res.headers().get_all(CONTENT_ENCODING).iter().count();
        assert_eq!(count, 1, "must have exactly one Content-Encoding header");
    }

    #[tokio::test]
    async fn test_vary_accept_encoding_is_not_duplicated() {
        #[handler]
        async fn hello_with_vary(res: &mut Response) {
            res.headers_mut()
                .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
            res.render(Text::Plain("hello"));
        }

        let comp_handler = Compression::new().min_length(1);
        let router =
            Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello_with_vary));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(router)
            .await;

        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        let vary_accept_encoding_count = res
            .headers()
            .get_all(VARY)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .filter(|value| value.trim().eq_ignore_ascii_case("accept-encoding"))
            .count();
        assert_eq!(vary_accept_encoding_count, 1);
    }

    #[tokio::test]
    async fn test_head_matches_streamed_get_compression_threshold() {
        #[handler]
        async fn hello_stream(res: &mut Response) {
            res.status_code(StatusCode::OK);
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            res.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("5"));
            res.stream(futures_util::stream::once(async {
                Ok::<_, std::io::Error>("hello")
            }));
        }

        #[handler]
        async fn hello_head(res: &mut Response) {
            res.status_code(StatusCode::OK);
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            res.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("5"));
        }

        let compressed_router = Router::with_hoop(Compression::new().min_length(1)).push(
            Router::with_path("hello")
                .get(hello_stream)
                .head(hello_head),
        );
        let compressed_service = Service::new(compressed_router);

        let compressed_get = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(&compressed_service)
            .await;
        let mut compressed_head = TestClient::head("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(&compressed_service)
            .await;

        assert_eq!(
            compressed_get.headers().get(CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        assert_eq!(
            compressed_head.headers().get(CONTENT_ENCODING),
            compressed_get.headers().get(CONTENT_ENCODING)
        );
        assert_eq!(
            compressed_head.headers().get(VARY),
            compressed_get.headers().get(VARY)
        );
        assert!(compressed_head.headers().get(CONTENT_LENGTH).is_none());
        assert_eq!(compressed_head.take_string().await.unwrap(), "");

        let uncompressed_router = Router::with_hoop(Compression::new().min_length(10)).push(
            Router::with_path("hello")
                .get(hello_stream)
                .head(hello_head),
        );
        let uncompressed_service = Service::new(uncompressed_router);

        let uncompressed_get = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(&uncompressed_service)
            .await;
        let mut uncompressed_head = TestClient::head("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(&uncompressed_service)
            .await;

        assert!(uncompressed_get.headers().get(CONTENT_ENCODING).is_none());
        assert!(uncompressed_head.headers().get(CONTENT_ENCODING).is_none());
        assert_eq!(
            uncompressed_head.headers().get(VARY),
            uncompressed_get.headers().get(VARY)
        );
        assert_eq!(
            uncompressed_head.headers().get(CONTENT_LENGTH),
            uncompressed_get.headers().get(CONTENT_LENGTH)
        );
        assert_eq!(uncompressed_head.take_string().await.unwrap(), "");
    }

    #[tokio::test]
    async fn test_head_matches_buffered_get_below_min_length() {
        #[handler]
        async fn hello_head(res: &mut Response) {
            res.status_code(StatusCode::OK);
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            res.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("5"));
        }

        let router = Router::with_hoop(Compression::new().min_length(10))
            .push(Router::with_path("hello").get(hello).head(hello_head));
        let service = Service::new(router);

        let get = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(&service)
            .await;
        let mut head = TestClient::head("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(&service)
            .await;

        assert!(get.headers().get(CONTENT_ENCODING).is_none());
        assert!(head.headers().get(CONTENT_ENCODING).is_none());
        assert_eq!(head.headers().get(VARY), get.headers().get(VARY));
        assert_eq!(head.headers().get(CONTENT_LENGTH).unwrap(), "5");
        assert_eq!(head.take_string().await.unwrap(), "");
    }

    #[tokio::test]
    async fn test_force_priority() {
        let comp_handler = Compression::new()
            .disable_all()
            .enable_brotli(CompressionLevel::Default)
            .enable_gzip(CompressionLevel::Default)
            .min_length(1)
            .force_priority(true);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let mut res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "gzip, br", true)
            .send(router)
            .await;
        assert_eq!(res.headers().get(CONTENT_ENCODING).unwrap(), "br");
        let content = res.take_string().await.unwrap();
        assert_eq!(content, "hello");
    }

    // Tests for CompressionLevel
    #[test]
    fn test_compression_level_default() {
        let level: CompressionLevel = Default::default();
        assert_eq!(level, CompressionLevel::Default);
    }

    #[test]
    fn test_compression_level_fastest() {
        let level = CompressionLevel::Fastest;
        assert_eq!(level, CompressionLevel::Fastest);
    }

    #[test]
    fn test_compression_level_minsize() {
        let level = CompressionLevel::Minsize;
        assert_eq!(level, CompressionLevel::Minsize);
    }

    #[test]
    fn test_compression_level_precise() {
        let level = CompressionLevel::Precise(5);
        assert_eq!(level, CompressionLevel::Precise(5));
    }

    #[test]
    fn test_compression_level_clone() {
        let level = CompressionLevel::Fastest;
        let cloned = level;
        assert_eq!(level, cloned);
    }

    #[test]
    fn test_compression_level_copy() {
        let level = CompressionLevel::Default;
        let copied = level;
        assert_eq!(level, copied);
    }

    #[test]
    fn test_compression_level_debug() {
        let level = CompressionLevel::Fastest;
        let debug_str = format!("{level:?}");
        assert!(debug_str.contains("Fastest"));
    }

    // Tests for CompressionAlgo
    #[cfg(feature = "gzip")]
    #[test]
    fn test_compression_algo_gzip_from_str() {
        let algo: CompressionAlgo = "gzip".parse().unwrap();
        assert_eq!(algo, CompressionAlgo::Gzip);
    }

    #[cfg(feature = "brotli")]
    #[test]
    fn test_compression_algo_brotli_from_str() {
        let algo: CompressionAlgo = "br".parse().unwrap();
        assert_eq!(algo, CompressionAlgo::Brotli);

        let algo: CompressionAlgo = "brotli".parse().unwrap();
        assert_eq!(algo, CompressionAlgo::Brotli);
    }

    #[cfg(feature = "deflate")]
    #[test]
    fn test_compression_algo_deflate_from_str() {
        let algo: CompressionAlgo = "deflate".parse().unwrap();
        assert_eq!(algo, CompressionAlgo::Deflate);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn test_compression_algo_zstd_from_str() {
        let algo: CompressionAlgo = "zstd".parse().unwrap();
        assert_eq!(algo, CompressionAlgo::Zstd);
    }

    #[test]
    fn test_compression_algo_unknown_from_str() {
        let result: Result<CompressionAlgo, _> = "unknown".parse();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .contains("unknown compression algorithm")
        );
    }

    #[cfg(feature = "gzip")]
    #[test]
    fn test_compression_algo_gzip_display() {
        let algo = CompressionAlgo::Gzip;
        assert_eq!(format!("{algo}"), "gzip");
    }

    #[cfg(feature = "brotli")]
    #[test]
    fn test_compression_algo_brotli_display() {
        let algo = CompressionAlgo::Brotli;
        assert_eq!(format!("{algo}"), "br");
    }

    #[cfg(feature = "deflate")]
    #[test]
    fn test_compression_algo_deflate_display() {
        let algo = CompressionAlgo::Deflate;
        assert_eq!(format!("{algo}"), "deflate");
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn test_compression_algo_zstd_display() {
        let algo = CompressionAlgo::Zstd;
        assert_eq!(format!("{algo}"), "zstd");
    }

    #[cfg(feature = "gzip")]
    #[test]
    fn test_compression_algo_into_header_value() {
        let algo = CompressionAlgo::Gzip;
        let header: HeaderValue = algo.into();
        assert_eq!(header, "gzip");
    }

    #[test]
    fn test_compression_algo_debug() {
        #[cfg(feature = "gzip")]
        {
            let algo = CompressionAlgo::Gzip;
            let debug_str = format!("{algo:?}");
            assert!(debug_str.contains("Gzip"));
        }
    }

    #[test]
    fn test_compression_algo_clone() {
        #[cfg(feature = "gzip")]
        {
            let algo = CompressionAlgo::Gzip;
            let cloned = algo;
            assert_eq!(algo, cloned);
        }
    }

    #[test]
    fn test_compression_algo_hash() {
        use std::collections::HashSet;
        #[cfg(feature = "gzip")]
        {
            let mut set = HashSet::new();
            set.insert(CompressionAlgo::Gzip);
            assert!(set.contains(&CompressionAlgo::Gzip));
        }
    }

    // Tests for Compression struct
    #[test]
    fn test_compression_new() {
        let comp = Compression::new();
        assert!(!comp.algos.is_empty());
        assert!(!comp.content_types.is_empty());
        assert_eq!(comp.min_length, 1024);
        assert!(!comp.force_priority);
    }

    #[test]
    fn test_compression_default() {
        let comp = Compression::default();
        assert!(!comp.algos.is_empty());
    }

    #[test]
    fn test_compression_disable_all() {
        let comp = Compression::new().disable_all();
        assert!(comp.algos.is_empty());
    }

    #[cfg(feature = "gzip")]
    #[test]
    fn test_compression_enable_gzip() {
        let comp = Compression::new()
            .disable_all()
            .enable_gzip(CompressionLevel::Fastest);
        assert!(comp.algos.contains_key(&CompressionAlgo::Gzip));
        assert_eq!(
            comp.algos.get(&CompressionAlgo::Gzip),
            Some(&CompressionLevel::Fastest)
        );
    }

    #[cfg(feature = "gzip")]
    #[test]
    fn test_compression_disable_gzip() {
        let comp = Compression::new().disable_gzip();
        assert!(!comp.algos.contains_key(&CompressionAlgo::Gzip));
    }

    #[cfg(feature = "brotli")]
    #[test]
    fn test_compression_enable_brotli() {
        let comp = Compression::new()
            .disable_all()
            .enable_brotli(CompressionLevel::Minsize);
        assert!(comp.algos.contains_key(&CompressionAlgo::Brotli));
    }

    #[cfg(feature = "brotli")]
    #[test]
    fn test_compression_disable_brotli() {
        let comp = Compression::new().disable_brotli();
        assert!(!comp.algos.contains_key(&CompressionAlgo::Brotli));
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn test_compression_enable_zstd() {
        let comp = Compression::new()
            .disable_all()
            .enable_zstd(CompressionLevel::Default);
        assert!(comp.algos.contains_key(&CompressionAlgo::Zstd));
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn test_compression_disable_zstd() {
        let comp = Compression::new().disable_zstd();
        assert!(!comp.algos.contains_key(&CompressionAlgo::Zstd));
    }

    #[cfg(feature = "deflate")]
    #[test]
    fn test_compression_enable_deflate() {
        let comp = Compression::new()
            .disable_all()
            .enable_deflate(CompressionLevel::Default);
        assert!(comp.algos.contains_key(&CompressionAlgo::Deflate));
    }

    #[cfg(feature = "deflate")]
    #[test]
    fn test_compression_disable_deflate() {
        let comp = Compression::new().disable_deflate();
        assert!(!comp.algos.contains_key(&CompressionAlgo::Deflate));
    }

    #[test]
    fn test_compression_min_length() {
        let comp = Compression::new().min_length(1024);
        assert_eq!(comp.min_length, 1024);
    }

    #[test]
    fn test_compression_force_priority() {
        let comp = Compression::new().force_priority(true);
        assert!(comp.force_priority);
    }

    #[test]
    fn test_compression_content_types() {
        let comp = Compression::new().content_types(&[mime::TEXT_PLAIN, mime::TEXT_HTML]);
        assert_eq!(comp.content_types.len(), 2);
        assert!(comp.content_types.contains(&mime::TEXT_PLAIN));
        assert!(comp.content_types.contains(&mime::TEXT_HTML));
    }

    #[test]
    fn test_compression_debug() {
        let comp = Compression::new();
        let debug_str = format!("{comp:?}");
        assert!(debug_str.contains("Compression"));
        assert!(debug_str.contains("algos"));
        assert!(debug_str.contains("content_types"));
    }

    #[test]
    fn test_compression_clone() {
        let comp = Compression::new().min_length(100);
        let cloned = comp.clone();
        assert_eq!(comp.min_length, cloned.min_length);
        assert_eq!(comp.algos.len(), cloned.algos.len());
    }

    // Tests for no compression scenarios
    #[tokio::test]
    async fn test_no_accept_encoding_header() {
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .send(router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn test_unsupported_encoding() {
        let comp_handler = Compression::new().min_length(1);
        let router = Router::with_hoop(comp_handler).push(Router::with_path("hello").get(hello));

        let res = TestClient::get("http://127.0.0.1:5801/hello")
            .add_header(ACCEPT_ENCODING, "unknown", true)
            .send(router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn test_empty_response() {
        #[handler]
        async fn empty() {}

        let comp_handler = Compression::new();
        let router = Router::with_hoop(comp_handler).push(Router::with_path("empty").get(empty));

        let res = TestClient::get("http://127.0.0.1:5801/empty")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn test_chained_configuration() {
        #[cfg(all(feature = "gzip", feature = "brotli"))]
        {
            let comp_handler = Compression::new()
                .disable_all()
                .enable_gzip(CompressionLevel::Fastest)
                .enable_brotli(CompressionLevel::Default)
                .min_length(1)
                .force_priority(false)
                .content_types(&[mime::TEXT_PLAIN]);

            assert_eq!(comp_handler.algos.len(), 2);
            assert_eq!(comp_handler.min_length, 1);
            assert!(!comp_handler.force_priority);
            assert_eq!(comp_handler.content_types.len(), 1);
        }
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn sse_event_stream_is_excluded_by_default_wildcard_unless_explicitly_enabled() {
        #[handler]
        async fn sse_endpoint(res: &mut Response) {
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
            res.body(ResBody::Once(bytes::Bytes::from(
                "data: ping\n\n".repeat(200),
            )));
        }

        let default_router = Router::with_hoop(Compression::new()).get(sse_endpoint);
        let res = TestClient::get("http://127.0.0.1:5801/")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(default_router)
            .await;
        assert!(res.headers().get(CONTENT_ENCODING).is_none());

        let opt_in_router =
            Router::with_hoop(Compression::new().content_types(&[mime::TEXT_EVENT_STREAM]))
                .get(sse_endpoint);
        let res = TestClient::get("http://127.0.0.1:5801/")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(opt_in_router)
            .await;
        assert_eq!(res.headers()[CONTENT_ENCODING], "gzip");
    }

    #[tokio::test]
    async fn e2e_chunks_lookahead_overflow_preserves_full_payload_across_algorithms() {
        use std::collections::VecDeque;
        use std::io::Read;

        use bytes::Bytes;

        #[handler]
        async fn two_10k_chunks(res: &mut Response) {
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            res.body(ResBody::Chunks(VecDeque::from([
                Bytes::from(vec![b'a'; 10 * 1024]),
                Bytes::from(vec![b'b'; 10 * 1024]),
            ])));
        }

        #[handler]
        async fn three_coalesced_chunks(res: &mut Response) {
            res.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            res.body(ResBody::Chunks(VecDeque::from([
                Bytes::from(vec![b'a'; 10 * 1024]),
                Bytes::from(vec![b'b'; 5 * 1024]),
                Bytes::from(vec![b'c'; 10 * 1024]),
            ])));
        }

        let mut expected_two = vec![b'a'; 10 * 1024];
        expected_two.extend_from_slice(&vec![b'b'; 10 * 1024]);

        let mut expected_three = vec![b'a'; 10 * 1024];
        expected_three.extend_from_slice(&vec![b'b'; 5 * 1024]);
        expected_three.extend_from_slice(&vec![b'c'; 10 * 1024]);

        let encodings: &[(&str, fn(&[u8]) -> Vec<u8>)] = &[
            #[cfg(feature = "gzip")]
            ("gzip", |raw| {
                let mut out = Vec::new();
                flate2::read::GzDecoder::new(raw)
                    .read_to_end(&mut out)
                    .unwrap();
                out
            }),
            #[cfg(feature = "brotli")]
            ("br", |raw| {
                let mut out = Vec::new();
                brotli::Decompressor::new(raw, 4096)
                    .read_to_end(&mut out)
                    .unwrap();
                out
            }),
            #[cfg(feature = "deflate")]
            ("deflate", |raw| {
                let mut out = Vec::new();
                flate2::read::ZlibDecoder::new(raw)
                    .read_to_end(&mut out)
                    .unwrap();
                out
            }),
            #[cfg(feature = "zstd")]
            ("zstd", |raw| zstd::stream::decode_all(raw).unwrap()),
        ];

        let service = salvo_core::Service::new(
            Router::with_hoop(Compression::new())
                .push(Router::with_path("two").get(two_10k_chunks))
                .push(Router::with_path("three").get(three_coalesced_chunks)),
        );

        for &(encoding, decompress) in encodings {
            let mut res_two = TestClient::get("http://127.0.0.1:5801/two")
                .add_header(ACCEPT_ENCODING, encoding, true)
                .send(&service)
                .await;
            assert_eq!(res_two.headers()[CONTENT_ENCODING], encoding);
            let body_two = res_two.take_bytes(None).await.unwrap();
            let decoded_two = decompress(&body_two);
            assert_eq!(decoded_two.len(), 20 * 1024, "encoding={encoding}");
            assert_eq!(decoded_two, expected_two, "encoding={encoding}");

            let mut res_three = TestClient::get("http://127.0.0.1:5801/three")
                .add_header(ACCEPT_ENCODING, encoding, true)
                .send(&service)
                .await;
            assert_eq!(res_three.headers()[CONTENT_ENCODING], encoding);
            let body_three = res_three.take_bytes(None).await.unwrap();
            let decoded_three = decompress(&body_three);
            assert_eq!(decoded_three.len(), 25 * 1024, "encoding={encoding}");
            assert_eq!(decoded_three, expected_three, "encoding={encoding}");
        }
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn skip_sensitive_avoids_compressing_cookie_auth_and_private_responses_unless_public() {
        #[handler]
        async fn plain_page(res: &mut Response) {
            res.render("A".repeat(2048));
        }

        #[handler]
        async fn set_cookie_page(res: &mut Response) {
            res.headers_mut()
                .insert(SET_COOKIE, HeaderValue::from_static("sid=secret; HttpOnly"));
            res.render("B".repeat(2048));
        }

        #[handler]
        async fn private_page(res: &mut Response) {
            res.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("max-age=0, private=\"X-Secret\""),
            );
            res.render("C".repeat(2048));
        }

        #[handler]
        async fn public_page(res: &mut Response) {
            res.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=60"),
            );
            res.render("D".repeat(2048));
        }

        let service = salvo_core::Service::new(
            Router::with_hoop(Compression::new().skip_sensitive(true))
                .push(Router::with_path("plain").get(plain_page))
                .push(Router::with_path("set-cookie").get(set_cookie_page))
                .push(Router::with_path("private").get(private_page))
                .push(Router::with_path("public").get(public_page)),
        );

        // Anonymous public/plain page is still compressed.
        let anon = TestClient::get("http://127.0.0.1:5801/plain")
            .add_header(ACCEPT_ENCODING, "gzip", true)
            .send(&service)
            .await;
        assert_eq!(anon.headers().get(CONTENT_ENCODING).unwrap(), "gzip");

        // `Set-Cookie` and `Cache-Control: private` are NOT compressed.
        for path in ["set-cookie", "private"] {
            let mut res = TestClient::get(format!("http://127.0.0.1:5801/{path}"))
                .add_header(ACCEPT_ENCODING, "gzip", true)
                .send(&service)
                .await;
            assert!(
                !res.headers().contains_key(CONTENT_ENCODING),
                "{path} must remain uncompressed when skip_sensitive is enabled"
            );
            assert_eq!(res.take_string().await.unwrap().len(), 2048);
        }

        // Requests carrying `Cookie` or `Authorization` skip compression unless `Cache-Control:
        // public`.
        for (hdr, val) in [("cookie", "sid=123"), ("authorization", "Bearer tok")] {
            let cred_plain = TestClient::get("http://127.0.0.1:5801/plain")
                .add_header(ACCEPT_ENCODING, "gzip", true)
                .add_header(hdr, val, true)
                .send(&service)
                .await;
            assert!(!cred_plain.headers().contains_key(CONTENT_ENCODING));

            let cred_public = TestClient::get("http://127.0.0.1:5801/public")
                .add_header(ACCEPT_ENCODING, "gzip", true)
                .add_header(hdr, val, true)
                .send(&service)
                .await;
            assert_eq!(cred_public.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        }
    }
}
