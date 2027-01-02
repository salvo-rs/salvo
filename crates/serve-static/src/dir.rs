//! Serve static directories with directory listing support

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::{self, Debug, Display, Formatter, Write};
use std::fs::Metadata;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};

use jiff::Timestamp;
use salvo_core::fs::{NamedFile, extension_content_encoding};
use salvo_core::handler::Handler;
use salvo_core::http::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE};
use salvo_core::http::{
    self, HeaderValue, Method, Request, Response, StatusCode, StatusError, append_vary_header, mime,
};
use salvo_core::routing::{decode_url_path, redirect_to_dir_url};
use salvo_core::writing::Text;
use salvo_core::{Depot, FlowCtrl, IntoVecString, async_trait};
use serde::{Deserialize, Serialize};
use tokio::fs::DirEntry;

use super::path_policy::{self, Resolution};
use super::{StaticResource, StaticResourceAuthorizer, SymlinkPolicy};

/// Supported compression algorithms for serving compressed file variants
#[derive(Eq, PartialEq, Clone, Copy, Debug, Hash)]
#[non_exhaustive]
pub enum CompressionAlgo {
    /// Brotli compression
    Brotli,
    /// Deflate compression
    Deflate,
    /// Gzip compression
    Gzip,
    /// Zstandard compression
    Zstd,
}
impl FromStr for CompressionAlgo {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "br" | "brotli" => Ok(Self::Brotli),
            "deflate" => Ok(Self::Deflate),
            "gzip" | "x-gzip" => Ok(Self::Gzip),
            "zstd" => Ok(Self::Zstd),
            _ => Err(format!("unknown compression algorithm: {s}")),
        }
    }
}

impl Display for CompressionAlgo {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Brotli => write!(f, "br"),
            Self::Deflate => write!(f, "deflate"),
            Self::Gzip => write!(f, "gzip"),
            Self::Zstd => write!(f, "zstd"),
        }
    }
}

impl From<CompressionAlgo> for HeaderValue {
    #[inline]
    fn from(algo: CompressionAlgo) -> Self {
        match algo {
            CompressionAlgo::Brotli => Self::from_static("br"),
            CompressionAlgo::Deflate => Self::from_static("deflate"),
            CompressionAlgo::Gzip => Self::from_static("gzip"),
            CompressionAlgo::Zstd => Self::from_static("zstd"),
        }
    }
}

/// Trait for collecting static roots.
pub trait StaticRoots {
    /// Collect all static roots.
    fn collect(self) -> Vec<PathBuf>;
}

impl StaticRoots for &str {
    #[inline]
    fn collect(self) -> Vec<PathBuf> {
        vec![PathBuf::from(self)]
    }
}
impl StaticRoots for &String {
    #[inline]
    fn collect(self) -> Vec<PathBuf> {
        vec![PathBuf::from(self)]
    }
}
impl StaticRoots for String {
    #[inline]
    fn collect(self) -> Vec<PathBuf> {
        vec![PathBuf::from(self)]
    }
}
impl StaticRoots for PathBuf {
    #[inline]
    fn collect(self) -> Vec<PathBuf> {
        vec![self]
    }
}
impl<T> StaticRoots for Vec<T>
where
    T: Into<PathBuf> + AsRef<OsStr>,
{
    #[inline]
    fn collect(self) -> Vec<PathBuf> {
        self.iter().map(Into::into).collect()
    }
}
impl<T, const N: usize> StaticRoots for [T; N]
where
    T: Into<PathBuf> + AsRef<OsStr>,
{
    #[inline]
    fn collect(self) -> Vec<PathBuf> {
        self.iter().map(Into::into).collect()
    }
}

/// Handler that serves static files from directories.
///
/// This handler can serve files from one or more directory paths,
/// with support for directory listing, compressed file variants,
/// and default files.
/// Roots are searched in configured order for both ordinary and default files.
/// The first matching resource wins; later roots are not resolved after a hit.
///
/// # Examples
///
/// ```
/// use salvo_core::prelude::*;
/// use salvo_serve_static::StaticDir;
///
/// let router = Router::new().push(
///     Router::with_path("static/{**}").get(
///         StaticDir::new(["assets", "static"])
///             .defaults("index.html")
///             .auto_list(true),
///     ),
/// );
/// ```
///
/// `HEAD` requests are supported when the route is configured to match them. This lets clients
/// and caches check file metadata such as `Content-Length`, `ETag`, and `Last-Modified` without
/// downloading the response body.
///
/// **Filesystem trust boundary**: canonical-path checks reject stable symbolic links and
/// junctions that escape a configured root. They do not make path resolution and file
/// opening atomic. Untrusted actors must not be able to replace ancestor directories,
/// create or swap symlinks/junctions, or rename served paths while requests resolve them.
/// Store uploads in a separate area with restricted filesystem permissions; allowing file
/// contents to be uploaded alone does not imply permission to mutate directory topology.
///
/// **Security note**: a `HEAD` request still follows the same file lookup and metadata path as
/// `GET`. A client can send a very small request that makes the server touch the filesystem.
/// Enable `HEAD` at your own risk.
///
/// You can match both methods with a composed method filter:
///
/// ```
/// use salvo_core::prelude::*;
/// use salvo_core::routing::{Filter, filters};
/// use salvo_serve_static::StaticDir;
///
/// let router = Router::new().push(
///     Router::with_path("static/{**}")
///         .filter(filters::get().or(filters::head()))
///         .goal(
///             StaticDir::new(["assets", "static"])
///                 .defaults("index.html")
///                 .auto_list(true),
///         ),
/// );
/// ```
#[non_exhaustive]
pub struct StaticDir {
    /// Static root directories to search for files
    pub roots: Vec<PathBuf>,
    /// Chunk size for file reading (in bytes)
    pub chunk_size: Option<u64>,
    /// Small-file preload threshold for served files (in bytes)
    pub preload_threshold: Option<u64>,
    /// Whether to include dot files (files/directories starting with .)
    pub include_dot_files: bool,
    /// Require each requested path component to use its actual filesystem spelling.
    /// Enabled by default, including on case-insensitive filesystems.
    pub strict_path_check: bool,
    /// Policy for symbolic links and junctions beneath a configured root.
    /// Defaults to [`SymlinkPolicy::Deny`].
    pub symlink_policy: SymlinkPolicy,
    authorizer: Option<Arc<dyn StaticResourceAuthorizer>>,
    exclude_filters: Vec<Box<dyn Fn(&str) -> bool + Send + Sync>>,
    /// Whether to automatically list directories when default file isn't found
    pub auto_list: bool,
    /// Maximum directory entries examined for a listing, including hidden/excluded
    /// entries and internal enumeration needed to verify link targets.
    /// Defaults to 10,000. Exceeding it returns 503 without a partial listing.
    pub listing_max_entries: usize,
    /// Maximum encoded listing body size in bytes. Defaults to 2 MiB.
    /// Exceeding it returns 503 without a partial listing, for every supported format.
    pub listing_max_bytes: usize,
    /// Map of compression algorithms to file extensions for compressed variants
    pub compressed_variations: HashMap<CompressionAlgo, Vec<String>>,
    /// Default file names to look for in directories (e.g., "index.html")
    pub defaults: Vec<String>,
    /// Fallback file to serve when requested file isn't found
    pub fallback: Option<String>,
    /// Overrides the `Content-Disposition` type for every served file
    pub disposition_type: Option<String>,
    /// Whether to send `X-Content-Type-Options: nosniff`
    pub use_content_type_options: bool,
    /// Harden file delivery for untrusted/user-uploaded content by forcing
    /// `Content-Disposition: attachment`, `Content-Security-Policy: sandbox`,
    /// `X-Content-Type-Options: nosniff`, and disabling directory default index files.
    pub untrusted_files: bool,
}
impl Debug for StaticDir {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticDir")
            .field("roots", &self.roots)
            .field("chunk_size", &self.chunk_size)
            .field("preload_threshold", &self.preload_threshold)
            .field("include_dot_files", &self.include_dot_files)
            .field("strict_path_check", &self.strict_path_check)
            .field("symlink_policy", &self.symlink_policy)
            .field("has_authorizer", &self.authorizer.is_some())
            .field("auto_list", &self.auto_list)
            .field("listing_max_entries", &self.listing_max_entries)
            .field("listing_max_bytes", &self.listing_max_bytes)
            .field("compressed_variations", &self.compressed_variations)
            .field("defaults", &self.defaults)
            .field("fallback", &self.fallback)
            .field("disposition_type", &self.disposition_type)
            .field("use_content_type_options", &self.use_content_type_options)
            .field("untrusted_files", &self.untrusted_files)
            .finish()
    }
}
impl StaticDir {
    /// Creates a new `StaticDir`.
    #[inline]
    pub fn new<T: StaticRoots + Sized>(roots: T) -> Self {
        let mut compressed_variations = HashMap::new();
        compressed_variations.insert(CompressionAlgo::Brotli, vec!["br".to_owned()]);
        compressed_variations.insert(CompressionAlgo::Zstd, vec!["zst".to_owned()]);
        compressed_variations.insert(CompressionAlgo::Gzip, vec!["gz".to_owned()]);
        compressed_variations.insert(CompressionAlgo::Deflate, vec!["deflate".to_owned()]);

        Self {
            roots: roots.collect(),
            chunk_size: None,
            preload_threshold: None,
            include_dot_files: false,
            strict_path_check: true,
            symlink_policy: SymlinkPolicy::Deny,
            authorizer: None,
            exclude_filters: vec![],
            auto_list: false,
            listing_max_entries: 10_000,
            listing_max_bytes: 2 * 1024 * 1024,
            compressed_variations,
            defaults: vec![],
            fallback: None,
            disposition_type: None,
            use_content_type_options: true,
            untrusted_files: false,
        }
    }

    /// Sets the `Content-Disposition` type used for every served file, e.g.
    /// `inline` or `attachment`.
    ///
    /// By default the type is derived per file from its content type: `inline`
    /// for text, image, video and audio, `attachment` for everything else
    /// including XML-based documents such as `image/svg+xml` and `text/xml`.
    ///
    /// Forcing `inline` makes every file in the directory render in the browser,
    /// so only do it for directories whose contents you control. An SVG served
    /// inline runs its own `<script>` in the serving origin, which is stored XSS
    /// when the directory holds user uploads.
    #[inline]
    #[must_use]
    pub fn disposition_type(mut self, disposition_type: impl Into<String>) -> Self {
        self.disposition_type = Some(disposition_type.into());
        self
    }

    /// Specifies whether to send `X-Content-Type-Options: nosniff`.
    ///
    /// Default is true.
    #[inline]
    #[must_use]
    pub fn use_content_type_options(mut self, value: bool) -> Self {
        self.use_content_type_options = value;
        self
    }

    /// Harden delivery for directories that may contain untrusted or user-uploaded files.
    ///
    /// When enabled (`true`):
    /// - Every served file carries `Content-Disposition: attachment` (never `inline`),
    ///   `Content-Security-Policy: sandbox`, and `X-Content-Type-Options: nosniff`, preventing
    ///   uploaded `.html` / `.svg` files from executing scripts in the application's origin.
    /// - Directory [`defaults`](Self::defaults) (such as `index.html`) are not auto-resolved.
    #[inline]
    #[must_use]
    pub fn untrusted_files(mut self, enabled: bool) -> Self {
        self.untrusted_files = enabled;
        self
    }

    /// Sets include_dot_files.
    #[inline]
    #[must_use]
    pub fn include_dot_files(mut self, include_dot_files: bool) -> Self {
        self.include_dot_files = include_dot_files;
        self
    }

    /// Authorize the resolved resource before sending content, metadata, redirects,
    /// or directory listings. Returning `false` produces a terminal 404; fallback
    /// files and later roots are not tried after a denial.
    ///
    /// Policies also inspect default files, fallback files, compressed sidecars,
    /// and individual directory-listing entries. A synchronous closure can be used
    /// directly; implement [`StaticResourceAuthorizer`] for asynchronous checks.
    #[inline]
    #[must_use]
    pub fn authorize<A: StaticResourceAuthorizer + 'static>(mut self, authorizer: A) -> Self {
        self.authorizer = Some(Arc::new(authorizer));
        self
    }

    /// Require exact filesystem component spelling, including case and long names.
    ///
    /// Enabled by default. A spelling mismatch returns a terminal 404. Disabling
    /// this permits operating-system filename aliases; use resource authorization
    /// whenever the configured root contains non-public files.
    #[inline]
    #[must_use]
    pub fn strict_path_check(mut self, enabled: bool) -> Self {
        self.strict_path_check = enabled;
        self
    }

    /// Choose whether links beneath a configured root may be followed.
    ///
    /// The default rejects them. [`SymlinkPolicy::WithinRoot`] permits explicit
    /// links whose resolved targets remain inside that root. A configured root
    /// itself is an explicit mount and may be a link.
    #[inline]
    #[must_use]
    pub fn symlink_policy(mut self, policy: SymlinkPolicy) -> Self {
        self.symlink_policy = policy;
        self
    }

    /// Exclude files.
    ///
    /// The filter function returns true to exclude the file.
    #[inline]
    #[must_use]
    pub fn exclude<F>(mut self, filter: F) -> Self
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        self.exclude_filters.push(Box::new(filter));
        self
    }

    /// Sets the work and output budgets for automatic directory listings.
    ///
    /// At most `max_entries + 1` entries are fetched (the extra detects overflow),
    /// before metadata lookup or sorting beyond the budget. All entries count, including
    /// hidden and excluded names, and internal directory entries read to verify
    /// link targets. The encoded response is buffered up to `max_bytes`.
    /// A budget overflow returns `503 Service Unavailable`, never a truncated `200`.
    /// Zero permits only an empty directory / empty output, respectively.
    #[inline]
    #[must_use]
    pub fn listing_limits(mut self, max_entries: usize, max_bytes: usize) -> Self {
        self.listing_max_entries = max_entries;
        self.listing_max_bytes = max_bytes;
        self
    }

    /// Sets auto_list.
    #[inline]
    #[must_use]
    pub fn auto_list(mut self, auto_list: bool) -> Self {
        self.auto_list = auto_list;
        self
    }

    /// Sets compressed_variations.
    #[inline]
    #[must_use]
    pub fn compressed_variation<A>(mut self, algo: A, exts: &str) -> Self
    where
        A: Into<CompressionAlgo>,
    {
        self.compressed_variations.insert(
            algo.into(),
            exts.split(',').map(|s| s.trim().to_owned()).collect(),
        );
        self
    }

    /// Sets defaults.
    #[inline]
    #[must_use]
    pub fn defaults(mut self, defaults: impl IntoVecString) -> Self {
        self.defaults = defaults.into_vec_string();
        self
    }

    /// Sets fallback.
    #[must_use]
    pub fn fallback(mut self, fallback: impl Into<String>) -> Self {
        self.fallback = Some(fallback.into());
        self
    }

    /// During the file chunk read, the maximum read size at one time will affect the
    /// access experience and the demand for server memory.
    ///
    /// This controls streaming chunks and does not change `NamedFile`'s small-file preload
    /// threshold.
    ///
    /// Please set it according to your own situation.
    ///
    /// The default is 1M.
    #[inline]
    #[must_use]
    pub fn chunk_size(mut self, size: u64) -> Self {
        self.chunk_size = Some(size);
        self
    }

    /// Sets the small-file preload threshold.
    ///
    /// Full responses at or below this threshold are read after conditional and range
    /// checks and sent from memory. Larger files are streamed in chunks. Set this to `0` to
    /// disable preloading for non-empty files.
    #[inline]
    #[must_use]
    pub fn preload_threshold(mut self, threshold: u64) -> Self {
        self.preload_threshold = Some(threshold);
        self
    }

    #[inline]
    fn is_compressed_ext(&self, ext: &str) -> bool {
        for exts in self.compressed_variations.values() {
            if exts.iter().any(|e| e == ext) {
                return true;
            }
        }
        false
    }
}

static LISTING_FORMATS: LazyLock<[mime::Mime; 5]> = LazyLock::new(|| {
    [
        mime::TEXT_HTML_UTF_8,
        "application/json; charset=utf-8"
            .parse()
            .expect("valid MIME"),
        "application/xml; charset=utf-8"
            .parse()
            .expect("valid MIME"),
        mime::TEXT_PLAIN_UTF_8,
        "text/xml; charset=utf-8".parse().expect("valid MIME"),
    ]
});

fn listing_read_error(error: std::io::Error) -> StatusError {
    tracing::warn!(?error, "unable to read directory listing");
    StatusError::internal_server_error().brief("Unable to read directory listing")
}

struct CanonicalRoot {
    path: PathBuf,
    canonical_path: PathBuf,
}

struct ResolvedPath {
    path: PathBuf,
    canonical_parent: Option<PathBuf>,
    logical_path: PathBuf,
    configured_root: PathBuf,
    canonical_root: PathBuf,
    metadata: Metadata,
    file: Option<std::fs::File>,
}

impl StaticDir {
    async fn collect_listing(
        &self,
        req: &Request,
        depot: &Depot,
        directory: &ResolvedPath,
        mut poll_entry: impl FnMut(&mut Context<'_>) -> Poll<io::Result<Option<DirEntry>>> + Send,
    ) -> Result<CurrentInfo, StatusError> {
        let mut files = HashMap::new();
        let mut dirs = HashMap::new();
        let mut budget = path_policy::EntryBudget::new(self.listing_max_entries);
        while let Some(entry) = std::future::poll_fn(&mut poll_entry)
            .await
            .map_err(listing_read_error)?
        {
            if !budget.visit() {
                return Err(StatusError::service_unavailable()
                    .brief("Directory listing entry limit exceeded"));
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if self.include_dot_files || !file_name.starts_with('.') {
                let logical_entry_path = directory.logical_path.join(entry.file_name());
                let raw_path = path_slash::PathBufExt::to_slash_lossy(&logical_entry_path);
                if self.exclude_filters.iter().any(|filter| filter(&raw_path)) {
                    continue;
                }
                let resolved = path_policy::resolve_entry(
                    &directory.canonical_root,
                    &entry,
                    self.strict_path_check,
                    self.symlink_policy,
                    &mut budget,
                )
                .await;
                if budget.exceeded() {
                    return Err(StatusError::service_unavailable()
                        .brief("Directory listing entry limit exceeded"));
                }
                let Resolution::Found {
                    path,
                    canonical_parent,
                    metadata,
                } = resolved
                else {
                    continue;
                };
                let Ok(Some(path)) = self.filter_resolved_path(
                    &directory.configured_root,
                    &directory.canonical_root,
                    logical_entry_path,
                    path,
                    canonical_parent,
                    metadata,
                    true,
                ) else {
                    continue;
                };
                if !self.authorize_resource(req, depot, &path).await {
                    continue;
                }
                if path.metadata.is_dir() {
                    dirs.entry(file_name).or_insert(path.metadata);
                } else if path.metadata.is_file() {
                    files.entry(file_name).or_insert(path.metadata);
                }
            }
        }
        let mut files: Vec<FileInfo> = files
            .into_iter()
            .map(|(name, metadata)| FileInfo::new(name, &metadata))
            .collect();
        files.sort_by(|a, b| a.name.cmp(&b.name));
        let mut dirs: Vec<DirInfo> = dirs
            .into_iter()
            .map(|(name, metadata)| DirInfo::new(name, &metadata))
            .collect();
        dirs.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(CurrentInfo::new(
            decode_url_path(req.uri().path()).into_owned(),
            files,
            dirs,
        ))
    }

    async fn canonical_roots(&self) -> Vec<CanonicalRoot> {
        // `roots` is public, so derive canonical roots from the current value.
        let mut roots = Vec::with_capacity(self.roots.len());
        for root in &self.roots {
            if let Ok(canonical) = tokio::fs::canonicalize(root).await {
                roots.push(CanonicalRoot {
                    path: root.clone(),
                    canonical_path: canonical,
                });
            }
        }
        roots
    }

    async fn resolve_root_path(
        &self,
        root: &CanonicalRoot,
        path: PathBuf,
        apply_exclude_filters: bool,
    ) -> Result<Option<ResolvedPath>, ()> {
        if apply_exclude_filters {
            let raw_path = path_slash::PathBufExt::to_slash_lossy(&path);
            if self.exclude_filters.iter().any(|filter| filter(&raw_path)) {
                return Ok(None);
            }
        }

        let Ok(requested_relative) = path.strip_prefix(&root.path) else {
            return Err(());
        };
        let (canonical_path, canonical_parent, metadata) = match path_policy::resolve(
            &root.canonical_path,
            requested_relative,
            self.strict_path_check,
            self.symlink_policy,
        )
        .await
        {
            Resolution::Found {
                path,
                canonical_parent,
                metadata,
            } => (path, canonical_parent, metadata),
            Resolution::Missing => return Ok(None),
            Resolution::Rejected => return Err(()),
        };
        self.filter_resolved_path(
            &root.path,
            &root.canonical_path,
            path,
            canonical_path,
            canonical_parent,
            metadata,
            apply_exclude_filters,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn filter_resolved_path(
        &self,
        configured_root: &Path,
        root: &Path,
        logical_path: PathBuf,
        canonical_path: PathBuf,
        canonical_parent: Option<PathBuf>,
        metadata: Metadata,
        apply_exclude_filters: bool,
    ) -> Result<Option<ResolvedPath>, ()> {
        let relative_path = canonical_path.strip_prefix(root).map_err(|_| ())?;
        if apply_exclude_filters {
            let resolved = path_slash::PathBufExt::to_slash_lossy(&canonical_path);
            if self.exclude_filters.iter().any(|filter| filter(&resolved)) {
                return Ok(None);
            }
        }
        // Windows 8.3 aliases can resolve to dot files even when the requested
        // path has no dot segments. Check the resolved path below the root too;
        // the configured root itself may legitimately have a dot-prefixed name.
        if !self.include_dot_files
            && relative_path
                .components()
                .any(|component| component.as_os_str().as_encoded_bytes().starts_with(b"."))
        {
            return Ok(None);
        }
        Ok(Some(ResolvedPath {
            path: canonical_path,
            canonical_parent,
            logical_path,
            configured_root: configured_root.to_owned(),
            canonical_root: root.to_owned(),
            metadata,
            file: None,
        }))
    }

    async fn resolve_relative_path(
        &self,
        root: &CanonicalRoot,
        rel_path: impl AsRef<Path>,
    ) -> Result<Option<ResolvedPath>, ()> {
        self.resolve_root_path(root, root.path.join(rel_path), true)
            .await
    }

    async fn resolve_in_canonical_dir(
        &self,
        configured_root: &Path,
        canonical_root: &Path,
        canonical_dir: &Path,
        logical_path: PathBuf,
        child_relative: &Path,
    ) -> Result<Option<ResolvedPath>, ()> {
        let raw_path = path_slash::PathBufExt::to_slash_lossy(&logical_path);
        if self.exclude_filters.iter().any(|filter| filter(&raw_path)) {
            return Ok(None);
        }
        let (canonical_path, canonical_parent, metadata) = match path_policy::resolve_from_dir(
            canonical_root,
            canonical_dir,
            child_relative,
            self.strict_path_check,
            self.symlink_policy,
        )
        .await
        {
            Resolution::Found {
                path,
                canonical_parent,
                metadata,
            } => (path, canonical_parent, metadata),
            Resolution::Missing => return Ok(None),
            Resolution::Rejected => return Err(()),
        };
        self.filter_resolved_path(
            configured_root,
            canonical_root,
            logical_path,
            canonical_path,
            canonical_parent,
            metadata,
            true,
        )
    }

    async fn resolve_child_path(
        &self,
        configured_root: &Path,
        root: &Path,
        path: PathBuf,
    ) -> Result<Option<ResolvedPath>, ()> {
        let synthetic_root = CanonicalRoot {
            path: configured_root.to_owned(),
            canonical_path: root.to_owned(),
        };
        // Apply exclude filters here too: default files (e.g. `index.html`) and
        // compressed variants (e.g. `.gz`) must not bypass `exclude_filters`.
        self.resolve_root_path(&synthetic_root, path, true).await
    }

    async fn authorize_path(&self, req: &Request, depot: &Depot, path: &mut ResolvedPath) -> bool {
        if !path.metadata.is_file() && !path.metadata.is_dir() {
            return false;
        }
        // Retain the selected handle across asynchronous policy checks and response
        // construction. NamedFile must not reopen a pathname after authorization.
        if path.metadata.is_file() {
            let Ok(file) = tokio::fs::File::open(&path.path).await else {
                return false;
            };
            let Ok(metadata) = file.metadata().await else {
                return false;
            };
            if !metadata.is_file() {
                return false;
            }
            path.metadata = metadata;
            path.file = Some(file.into_std().await);
        }
        self.authorize_resource(req, depot, path).await
    }

    async fn authorize_resource(&self, req: &Request, depot: &Depot, path: &ResolvedPath) -> bool {
        if !path.metadata.is_file() && !path.metadata.is_dir() {
            return false;
        }
        if let Some(authorizer) = &self.authorizer {
            let resource = StaticResource::new(
                path.canonical_root.clone(),
                path.path.clone(),
                path.metadata.clone(),
            );
            authorizer.authorize(req, depot, &resource).await
        } else {
            true
        }
    }
}
#[derive(Serialize, Deserialize, Debug)]
struct CurrentInfo {
    path: String,
    files: Vec<FileInfo>,
    dirs: Vec<DirInfo>,
}
impl CurrentInfo {
    #[inline]
    fn new(path: String, files: Vec<FileInfo>, dirs: Vec<DirInfo>) -> Self {
        Self { path, files, dirs }
    }
}
#[derive(Serialize, Deserialize, Debug)]
struct FileInfo {
    name: String,
    size: u64,
    modified: Timestamp,
}
impl FileInfo {
    #[inline]
    #[must_use]
    fn new(name: String, metadata: &Metadata) -> Self {
        Self {
            name,
            size: metadata.len(),
            modified: metadata
                .modified()
                .ok()
                .and_then(|t| Timestamp::try_from(t).ok())
                .unwrap_or_else(Timestamp::now),
        }
    }
}
#[derive(Serialize, Deserialize, Debug)]
struct DirInfo {
    name: String,
    modified: Timestamp,
}
impl DirInfo {
    #[inline]
    fn new(name: String, metadata: &Metadata) -> Self {
        Self {
            name,
            modified: metadata
                .modified()
                .ok()
                .and_then(|t| Timestamp::try_from(t).ok())
                .unwrap_or_else(Timestamp::now),
        }
    }
}

#[async_trait]
impl Handler for StaticDir {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let req_path = req.uri().path();
        let Some(rel_path) = crate::resource_path(req, path_policy::valid_fs_component) else {
            res.render(StatusError::bad_request().brief("invalid static resource path"));
            return;
        };
        let has_dot_segment = rel_path.split('/').any(|part| part.starts_with('.'));
        let mut abs_path = None;
        let mut roots = Vec::new();
        if self.include_dot_files || !has_dot_segment {
            for configured in &self.roots {
                let Ok(canonical_path) = tokio::fs::canonicalize(configured).await else {
                    continue;
                };
                roots.push(CanonicalRoot {
                    path: configured.clone(),
                    canonical_path,
                });
                let root = roots.last().expect("root was inserted");
                // Check each component before following links or handing the
                // resolved resource to the authorization policy.
                let Ok(candidate) = self.resolve_relative_path(root, &rel_path).await else {
                    res.render(StatusError::not_found());
                    return;
                };
                if let Some(mut path) = candidate {
                    if !self.authorize_path(req, depot, &mut path).await {
                        res.render(StatusError::not_found());
                        return;
                    }
                    if path.metadata.is_dir() {
                        if !req_path.ends_with('/') && !req_path.is_empty() {
                            redirect_to_dir_url(req.uri(), res);
                            return;
                        }

                        if !self.untrusted_files {
                            for default_file in &self.defaults {
                                let default_path = path.logical_path.join(default_file);
                                let Ok(candidate) = self
                                    .resolve_in_canonical_dir(
                                        &path.configured_root,
                                        &path.canonical_root,
                                        &path.path,
                                        default_path,
                                        Path::new(default_file),
                                    )
                                    .await
                                else {
                                    res.render(StatusError::not_found());
                                    return;
                                };
                                let Some(mut default_path) = candidate else {
                                    continue;
                                };
                                if default_path.metadata.is_file() {
                                    if !self.authorize_path(req, depot, &mut default_path).await {
                                        res.render(StatusError::not_found());
                                        return;
                                    }
                                    abs_path = Some(default_path);
                                    break;
                                }
                            }
                        }

                        if self.auto_list && abs_path.is_none() {
                            abs_path = Some(path);
                        }
                        if abs_path.is_some() {
                            break;
                        }
                    } else if path.metadata.is_file() {
                        abs_path = Some(path);
                        break;
                    }
                }
            }
        }
        let fallback = self.fallback.as_deref().unwrap_or_default();
        if abs_path.is_none() && !fallback.is_empty() && is_safe_relative_path(fallback) {
            if roots.is_empty() && !self.include_dot_files && has_dot_segment {
                roots = self.canonical_roots().await;
            }
            for root in &roots {
                let Ok(candidate) = self.resolve_relative_path(root, fallback).await else {
                    res.render(StatusError::not_found());
                    return;
                };
                if let Some(mut path) = candidate {
                    if !path.metadata.is_file() {
                        continue;
                    }
                    if !self.authorize_path(req, depot, &mut path).await {
                        res.render(StatusError::not_found());
                        return;
                    }
                    abs_path = Some(path);
                    break;
                }
            }
        }

        let Some(abs_path) = abs_path else {
            res.render(StatusError::not_found());
            return;
        };

        if abs_path.metadata.is_file() {
            let canonical_root = abs_path.canonical_root;
            let canonical_parent = abs_path.canonical_parent;
            let configured_root = abs_path.configured_root;
            let mut opened_file = abs_path.file;
            let logical_path = abs_path.logical_path;
            let ext = logical_path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_lowercase());
            let is_compressed_ext = ext
                .as_deref()
                .map(|ext| self.is_compressed_ext(ext))
                .unwrap_or(false);
            // A `.svgz` already is a gzip stream. Serving a precompressed variant of
            // one would stack a second coding on top, and only the outer coding can
            // be reported, so the client would strip that and be left holding gzip
            // bytes labelled `image/svg+xml`. Serve the file itself instead.
            let stored_encoding = ext.as_deref().and_then(extension_content_encoding);
            let is_self_coded_ext = stored_encoding.is_some();
            let mut content_encoding = None;
            // The selected representation or a 406 can depend on Accept-Encoding,
            // including files whose extension implies a stored content coding.
            let mut varies_on_accept_encoding = true;
            // Match only ASCII extensions (consistent with `extension_content_encoding`)
            // so Unicode case-folding lookalikes (e.g. `.ſhtml` or `.ſvgz`) cannot alias
            // `text/html` or `image/svg+xml`.
            let content_type = logical_path
                .extension()
                .and_then(|s| s.to_str())
                .filter(|ext| ext.is_ascii())
                .and_then(|ext| mime_infer::from_ext(ext).first());
            // Captured before the compressed-variant lookup may replace the path:
            // a download must be named after the resource that was requested, not
            // after the sidecar the bytes happen to be read from.
            let requested_name = logical_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());

            // Accept-Encoding has list semantics across field lines.
            // Borrow the common single-field value and only allocate
            // when there are more preferences to combine.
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
            let preferences = http::parse_accept_encoding_with_quality(&header);
            let quality = |name: &str| {
                preferences
                    .iter()
                    .filter(|(coding, _)| coding == name || name == "gzip" && coding == "x-gzip")
                    .map(|(_, q)| *q)
                    .max()
            };
            let identity = quality("identity").map_or(quality("*") != Some(0), |q| q > 0);
            if let Some(coding) = stored_encoding {
                // An absent field accepts every coding; an empty field accepts none.
                // Self-coded formats cannot fall back to identity bytes or stack a
                // sidecar on the stored coding, so reject an unacceptable coding.
                let acceptable = !req.headers().contains_key(ACCEPT_ENCODING)
                    || quality(coding)
                        .or_else(|| quality("*"))
                        .is_some_and(|q| q > 0);
                if !acceptable {
                    res.render(StatusError::not_acceptable());
                    append_vary_header(res.headers_mut(), "accept-encoding");
                    return;
                }
            }
            let named_path = if !is_compressed_ext && !is_self_coded_ext {
                if !self.compressed_variations.is_empty() {
                    // Even an identity response participates in negotiation.
                    // Its Vary policy must not depend on this request's header.
                    varies_on_accept_encoding = true;
                    let mut new_abs_path = None;
                    if !header.is_empty() && header != "identity" {
                        // Preferences are sorted by descending quality. Keep the first
                        // occurrence of each coding, including aliases and repeated fields.
                        let mut candidates = Vec::new();
                        let mut wildcard_seen = false;
                        for (name, level) in &preferences {
                            if *level == 0 {
                                continue;
                            }
                            if name == "identity" {
                                break;
                            }
                            if name == "*" {
                                if wildcard_seen {
                                    continue;
                                }
                                wildcard_seen = true;
                                candidates.extend(
                                    [
                                        CompressionAlgo::Brotli,
                                        CompressionAlgo::Zstd,
                                        CompressionAlgo::Gzip,
                                        CompressionAlgo::Deflate,
                                    ]
                                    .into_iter()
                                    .filter(|algo| {
                                        !preferences.iter().any(|(name, _)| {
                                            name.parse::<CompressionAlgo>().ok().as_ref()
                                                == Some(algo)
                                        })
                                    }),
                                );
                            } else if let Ok(algo) = name.parse::<CompressionAlgo>()
                                && !candidates.contains(&algo)
                            {
                                candidates.push(algo);
                            }
                        }
                        'accepted_encoding: for algo in candidates {
                            let Some(exts) = self.compressed_variations.get(&algo) else {
                                continue;
                            };
                            for zip_ext in exts {
                                let mut path = logical_path.clone();
                                path.as_mut_os_string().push(".");
                                path.as_mut_os_string().push(zip_ext.as_str());
                                let candidate = if let (Some(parent), Some(sidecar_name)) =
                                    (canonical_parent.as_deref(), path.file_name())
                                {
                                    let sidecar_name = sidecar_name.to_os_string();
                                    self.resolve_in_canonical_dir(
                                        &configured_root,
                                        &canonical_root,
                                        parent,
                                        path,
                                        Path::new(&sidecar_name),
                                    )
                                    .await
                                } else {
                                    self.resolve_child_path(&configured_root, &canonical_root, path)
                                        .await
                                };
                                let Ok(candidate) = candidate else {
                                    res.render(StatusError::not_found());
                                    return;
                                };
                                if let Some(mut sidecar) = candidate
                                    && sidecar.metadata.is_file()
                                {
                                    if !self.authorize_path(req, depot, &mut sidecar).await {
                                        res.render(StatusError::not_found());
                                        return;
                                    }
                                    opened_file = sidecar.file;
                                    new_abs_path = Some(sidecar.logical_path);
                                    content_encoding = Some(algo.to_string());
                                    break 'accepted_encoding;
                                }
                            }
                        }
                    }
                    if new_abs_path.is_none() && !identity {
                        res.render(StatusError::not_acceptable());
                        append_vary_header(res.headers_mut(), "accept-encoding");
                        return;
                    }
                    new_abs_path.unwrap_or(logical_path)
                } else {
                    logical_path
                }
            } else {
                logical_path
            };

            if content_encoding.is_none() && !is_self_coded_ext && !identity {
                res.render(StatusError::not_acceptable());
                append_vary_header(res.headers_mut(), "accept-encoding");
                return;
            }

            let (builder, varies_on_accept_encoding) = {
                let Some(file) = opened_file else {
                    res.render(StatusError::not_found());
                    return;
                };
                let mut builder = NamedFile::builder(named_path).file(file);
                if let Some(content_encoding) = content_encoding {
                    builder = builder.content_encoding(content_encoding);
                }
                if let Some(size) = self.chunk_size {
                    builder = builder.buffer_size(size);
                }
                if let Some(threshold) = self.preload_threshold {
                    builder = builder.preload_threshold(threshold);
                }
                if req.method() == Method::HEAD {
                    builder = builder.preload_threshold(0);
                }
                if let Some(content_type) = content_type {
                    builder = builder.content_type(content_type);
                }
                if let Some(requested_name) = requested_name {
                    builder = builder.disposition_name(requested_name);
                }
                if self.untrusted_files {
                    builder = builder
                        .disposition_type("attachment")
                        .use_content_type_options(true);
                } else {
                    if let Some(disposition_type) = &self.disposition_type {
                        builder = builder.disposition_type(disposition_type.clone());
                    }
                    builder = builder.use_content_type_options(self.use_content_type_options);
                }
                (builder, varies_on_accept_encoding)
            };
            if let Ok(named_file) = builder.build().await {
                named_file
                    .send_with_method(req.method(), req.headers(), res)
                    .await;
                if self.untrusted_files {
                    res.headers_mut().insert(
                        http::header::CONTENT_SECURITY_POLICY,
                        HeaderValue::from_static("sandbox"),
                    );
                }
                if varies_on_accept_encoding {
                    append_vary_header(res.headers_mut(), "accept-encoding");
                }
            } else {
                res.render(StatusError::internal_server_error().brief("read file failed"));
            }
        } else {
            append_vary_header(res.headers_mut(), "accept");
            let format = if req.headers().contains_key(ACCEPT) {
                let Some(format) = mime::negotiate_accept_mime(req, LISTING_FORMATS.as_slice())
                else {
                    res.render(StatusError::not_acceptable());
                    return;
                };
                format
            } else {
                mime::TEXT_HTML_UTF_8
            };
            let mut entries = match tokio::fs::read_dir(&abs_path.path).await {
                Ok(entries) => entries,
                Err(error) => {
                    res.render(listing_read_error(error));
                    return;
                }
            };
            let root = match self
                .collect_listing(req, depot, &abs_path, |cx| entries.poll_next_entry(cx))
                .await
            {
                Ok(root) => root,
                Err(error) => {
                    res.render(error);
                    return;
                }
            };
            let limit = self.listing_max_bytes;
            let listing = match format.subtype().as_ref() {
                "plain" => list_text(&root, limit).map(Text::Plain),
                "json" => list_json(&root, limit).map(Text::Json),
                "xml" => list_xml(&root, limit).map(Text::Xml),
                _ => list_html(&root, limit).map(Text::Html),
            };
            if let Some(listing) = listing {
                res.status_code(StatusCode::OK);
                res.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_str(format.as_ref()).expect("valid listing MIME"),
                );
                res.render(listing);
            } else {
                res.render(
                    StatusError::service_unavailable()
                        .brief("Directory listing byte limit exceeded"),
                );
            }
        }
    }
}

// Formatting and JSON serialization share a bounded sink, so escaping cannot grow
// an intermediate response beyond the configured output budget.
struct ListingOutput {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}
impl ListingOutput {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            exceeded: false,
        }
    }
    fn append(&mut self, bytes: &[u8]) -> bool {
        if self.exceeded || bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            false
        } else {
            self.bytes.extend_from_slice(bytes);
            true
        }
    }
    fn push_str(&mut self, text: &str) {
        self.append(text.as_bytes());
    }
    fn finish(self) -> Option<String> {
        if self.exceeded {
            None
        } else {
            String::from_utf8(self.bytes).ok()
        }
    }
}
impl fmt::Write for ListingOutput {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.append(text.as_bytes()) {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}
impl std::io::Write for ListingOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.append(bytes) {
            Ok(bytes.len())
        } else {
            Err(std::io::Error::other("listing output limit exceeded"))
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn list_json(current: &CurrentInfo, limit: usize) -> Option<String> {
    let mut out = ListingOutput::new(limit);
    serde_json::to_writer(&mut out, current).ok()?;
    out.finish()
}
fn listing_segment(name: &str) -> String {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

    // Listing names are decoded filesystem components. Escape literal percent
    // signs as well as query and fragment delimiters exactly once.
    const SEGMENT: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    utf8_percent_encode(name, SEGMENT).to_string()
}

fn list_xml(current: &CurrentInfo, limit: usize) -> Option<String> {
    let mut xml = ListingOutput::new(limit);
    xml.push_str("<list>");
    if current.dirs.is_empty() && current.files.is_empty() {
        xml.push_str("No files");
    } else {
        for dir in &current.dirs {
            if xml.exceeded {
                return None;
            }
            let _ = write!(
                xml,
                "<dir><name>{}</name><modified>{}</modified><link>{}</link></dir>",
                xml_escape(&dir.name),
                dir.modified.strftime("%Y-%m-%d %H:%M:%S"),
                listing_segment(&dir.name),
            );
        }
        for file in &current.files {
            if xml.exceeded {
                return None;
            }
            let _ = write!(
                xml,
                "<file><name>{}</name><modified>{}</modified><size>{}</size><link>{}</link></file>",
                xml_escape(&file.name),
                file.modified.strftime("%Y-%m-%d %H:%M:%S"),
                file.size,
                listing_segment(&file.name),
            );
        }
    }
    xml.push_str("</list>");
    xml.finish()
}

fn is_safe_relative_path(path: &str) -> bool {
    let path = Path::new(path);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

/// Escape the five XML special characters. Also used for HTML text nodes and
/// the page title in the directory listing: the escape set is identical, and
/// unlike percent-encoding it is an actual markup escaper.
fn xml_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn human_size(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"];
    let mut index = 0;
    let mut bytes = bytes as f64;

    while bytes >= 1024.0 && index < units.len() - 1 {
        bytes /= 1024.0;
        index += 1;
    }

    bytes = (bytes * 100.0).round() / 100.0;
    if bytes == 1024.0 && index < units.len() - 1 {
        index += 1;
        bytes = 1.0;
    }
    format!("{} {}", bytes, units[index])
}
fn list_html(current: &CurrentInfo, limit: usize) -> Option<String> {
    fn header_link(out: &mut ListingOutput, path: &str) {
        let _ = write!(out, r#"<a href="/">{HOME_ICON}</a>"#);
        let mut link = String::new();
        for seg in path
            .trim_start_matches('/')
            .trim_end_matches('/')
            .split('/')
        {
            // URL-encode the href, but entity-escape the visible text: percent
            // encoding is a URL escaper, not an HTML one, and it also renders
            // non-ASCII names as unreadable `%xx` runs.
            link.push('/');
            link.push_str(&listing_segment(seg));
            let _ = write!(out, r#"/<a href="{link}">{}</a>"#, xml_escape(seg));
        }
    }
    let mut html = ListingOutput::new(limit);
    let _ = write!(
        html,
        r#"<!DOCTYPE html><html><head>
        <meta charset="utf-8">
        <meta name="viewport" content="width=device-width">
        <title>{}</title>
        <style>{}</style></head><body><header><h3>Index of: "#,
        xml_escape(&current.path),
        HTML_STYLE,
    );
    header_link(&mut html, &current.path);
    let _ = write!(html, "</h3></header><hr/>");
    if current.dirs.is_empty() && current.files.is_empty() {
        let _ = write!(html, "<p>No files</p>");
    } else {
        let _ = write!(html, "<table><tr><th>");
        if !(current.path.is_empty() || current.path == "/") {
            let _ = write!(html, "<a href=\"../\">[..]</a>");
        }
        let _ = write!(
            html,
            "</th><th>Name</th><th>Last modified</th><th>Size</th></tr>"
        );
        for dir in &current.dirs {
            if html.exceeded {
                return None;
            }
            let _ = write!(
                html,
                r#"<tr><td>{}</td><td><a href="./{}/">{}</a></td><td>{}</td><td></td></tr>"#,
                DIR_ICON,
                listing_segment(&dir.name),
                xml_escape(&dir.name),
                dir.modified.strftime("%Y-%m-%d %H:%M:%S"),
            );
        }
        for file in &current.files {
            if html.exceeded {
                return None;
            }
            let _ = write!(
                html,
                r#"<tr><td>{}</td><td><a href="./{}">{}</a></td><td>{}</td><td>{}</td></tr>"#,
                FILE_ICON,
                listing_segment(&file.name),
                xml_escape(&file.name),
                file.modified.strftime("%Y-%m-%d %H:%M:%S"),
                human_size(file.size)
            );
        }
        let _ = write!(html, "</table>");
    }
    let _ = write!(
        html,
        r#"<hr/><footer><a href="https://salvo.rs" target="_blank">salvo</a></footer></body>"#
    );
    html.finish()
}
fn list_text(current: &CurrentInfo, limit: usize) -> Option<String> {
    use std::fmt::Write;
    let mut txt = ListingOutput::new(limit);
    let _ = write!(txt, "Directory: {}\n\n", current.path);
    for dir in &current.dirs {
        if txt.exceeded {
            return None;
        }
        let _ = writeln!(
            txt,
            "[DIR]  {}  {}",
            dir.modified.strftime("%Y-%m-%d %H:%M:%S"),
            dir.name,
        );
    }
    for file in &current.files {
        if txt.exceeded {
            return None;
        }
        let _ = writeln!(
            txt,
            "{:>10}  {}  {}",
            human_size(file.size),
            file.modified.strftime("%Y-%m-%d %H:%M:%S"),
            file.name,
        );
    }
    txt.finish()
}

const HTML_STYLE: &str = r#"
    :root {
        --bg-color: #fff;
        --text-color: #222;
        --link-color: #0366d6;
        --link-visited-color: #f22526;
        --dir-icon-color: #79b8ff;
        --file-icon-color: #959da5;
    }
    body {background: var(--bg-color); color: var(--text-color);}
    a {text-decoration:none;color:var(--link-color);}
    a:visited {color: var(--link-visited-color);}
    a:hover {text-decoration:underline;}
    header a {padding: 0 6px;}
    footer {text-align:center;font-size:12px;}
    table {text-align:left;border-collapse: collapse;}
    tr {border-bottom: solid 1px #ccc;}
    tr:last-child {border-bottom: none;}
    th, td {padding: 5px;}
    th:first-child,td:first-child {text-align: center;}
    svg[data-icon="dir"] {vertical-align: text-bottom; color: var(--dir-icon-color); fill: currentColor;}
    svg[data-icon="file"] {vertical-align: text-bottom; color: var(--file-icon-color); fill: currentColor;}
    svg[data-icon="home"] {width:18px;}
    @media (prefers-color-scheme: dark) {
        :root {
            --bg-color: #222;
            --text-color: #ddd;
            --link-color: #539bf5;
            --link-visited-color: #f25555;
            --dir-icon-color: #7da3d0;
            --file-icon-color: #545d68;
        }
    }"#;
const DIR_ICON: &str = r#"<svg aria-label="Directory" data-icon="dir" width="20" height="20" viewBox="0 0 512 512" version="1.1" role="img"><path fill="currentColor" d="M464 128H272l-64-64H48C21.49 64 0 85.49 0 112v288c0 26.51 21.49 48 48 48h416c26.51 0 48-21.49 48-48V176c0-26.51-21.49-48-48-48z"></path></svg>"#;
const FILE_ICON: &str = r#"<svg aria-label="File" data-icon="file" width="20" height="20" viewBox="0 0 384 512" version="1.1" role="img"><path d="M369.9 97.9L286 14C277 5 264.8-.1 252.1-.1H48C21.5 0 0 21.5 0 48v416c0 26.5 21.5 48 48 48h288c26.5 0 48-21.5 48-48V131.9c0-12.7-5.1-25-14.1-34zM332.1 128H256V51.9l76.1 76.1zM48 464V48h160v104c0 13.3 10.7 24 24 24h104v288H48z"/></svg>"#;
const HOME_ICON: &str = r#"<svg aria-hidden="true" data-icon="home" viewBox="0 0 576 512"><path fill="currentColor" d="M280.37 148.26L96 300.11V464a16 16 0 0 0 16 16l112.06-.29a16 16 0 0 0 15.92-16V368a16 16 0 0 1 16-16h64a16 16 0 0 1 16 16v95.64a16 16 0 0 0 16 16.05L464 480a16 16 0 0 0 16-16V300L295.67 148.26a12.19 12.19 0 0 0-15.3 0zM571.6 251.47L488 182.56V44.05a12 12 0 0 0-12-12h-56a12 12 0 0 0-12 12v72.61L318.47 43a48 48 0 0 0-61 0L4.34 251.47a12 12 0 0 0-1.6 16.9l25.5 31A12 12 0 0 0 45.15 301l235.22-193.74a12.19 12.19 0 0 1 15.3 0L530.9 301a12 12 0 0 0 16.9-1.6l25.5-31a12 12 0 0 0-1.7-16.93z"></path></svg>"#;

#[cfg(test)]
mod tests {
    use crate::dir::{
        CurrentInfo, DirInfo, FileInfo, human_size, is_safe_relative_path, list_html, xml_escape,
    };

    #[tokio::test]
    async fn listing_selects_an_acceptable_representation_and_merges_vary() {
        use salvo_core::http::{Response, StatusCode};
        use salvo_core::test::TestClient;
        use salvo_core::{Router, Service, handler};

        #[handler]
        async fn vary_language(res: &mut Response) {
            res.add_header("vary", "accept-language", false).unwrap();
        }
        let root = tempfile::tempdir().unwrap();
        let service = Service::new(
            Router::with_path("{*path}")
                .hoop(vary_language)
                .get(super::StaticDir::new(root.path().to_owned()).auto_list(true)),
        );
        for (fields, expected) in [
            (vec![], "text/html"),
            (vec!["text/html;q=0, application/json"], "application/json"),
            (
                vec!["text/html;q=0", "application/json"],
                "application/json",
            ),
            (vec!["application/*"], "application/json"),
            (vec!["text/*;q=0.8, text/html;q=0"], "text/plain"),
            (vec!["application/*+json, text/plain;q=0.5"], "text/plain"),
            (
                vec!["text/plain;q=1;charset=iso-8859-1, text/html;q=0.5"],
                "text/html",
            ),
            (vec!["application/xml"], "application/xml"),
            (vec!["text/xml"], "text/xml"),
        ] {
            let mut request = TestClient::get("http://localhost/");
            for field in fields {
                request = request.add_header("accept", field, false);
            }
            let res = request.send(&service).await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            assert_eq!(
                res.headers()["content-type"],
                format!("{expected}; charset=utf-8")
            );
            let varies: Vec<_> = res
                .headers()
                .get_all("vary")
                .iter()
                .map(|v| v.to_str().unwrap())
                .collect();
            assert!(varies.contains(&"accept") && varies.contains(&"accept-language"));
        }
        let res = TestClient::get("http://localhost/")
            .add_header("accept", "*/*;q=0", true)
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::NOT_ACCEPTABLE));
    }

    #[tokio::test]
    async fn directory_open_failure_does_not_render_an_empty_listing() {
        use salvo_core::http::StatusCode;
        use salvo_core::test::TestClient;
        use salvo_core::{Depot, Request, Router};

        use crate::StaticResource;
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("gone")).unwrap();
        let dir = super::StaticDir::new(root.path().to_owned())
            .auto_list(true)
            .authorize(|_: &Request, _: &Depot, resource: &StaticResource| {
                if resource.relative_path() == std::path::Path::new("gone") {
                    std::fs::remove_dir(resource.path()).unwrap();
                }
                true
            });
        let res = TestClient::get("http://localhost/gone/")
            .send(Router::with_path("{*path}").get(dir))
            .await;
        assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[tokio::test]
    async fn directory_iteration_failure_discards_visited_entries() {
        use salvo_core::http::StatusCode;
        use salvo_core::{Depot, Request};
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("visited"), b"x").unwrap();
        let dir = super::StaticDir::new(root.path().to_owned()).auto_list(true);
        let roots = dir.canonical_roots().await;
        let directory = dir
            .resolve_relative_path(&roots[0], "")
            .await
            .unwrap()
            .unwrap();
        let mut entries = tokio::fs::read_dir(root.path()).await.unwrap();
        let mut first = Some(entries.next_entry().await.unwrap().unwrap());
        let result = dir
            .collect_listing(&Request::new(), &Depot::new(), &directory, |_| {
                std::task::Poll::Ready(match first.take() {
                    Some(entry) => Ok(Some(entry)),
                    None => Err(std::io::Error::other("directory unavailable")),
                })
            })
            .await;
        assert_eq!(result.unwrap_err().code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn listing_budgets_apply_to_every_format_and_hidden_entries() {
        use salvo_core::http::StatusCode;
        use salvo_core::test::{ResponseExt, TestClient};
        use salvo_core::{Router, Service};
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("visible"), b"x").unwrap();
        std::fs::write(root.path().join(".hidden"), b"x").unwrap();
        for accept in [
            "text/plain",
            "application/json",
            "application/xml",
            "text/html",
        ] {
            for (entries, bytes, expected) in [
                (1, 100_000, StatusCode::SERVICE_UNAVAILABLE),
                (2, 1, StatusCode::SERVICE_UNAVAILABLE),
                (2, 100_000, StatusCode::OK),
            ] {
                let handler = super::StaticDir::new(root.path().to_path_buf())
                    .auto_list(true)
                    .listing_limits(entries, bytes);
                let service = Service::new(Router::with_path("{**path}").goal(handler));
                let mut res = TestClient::get("http://localhost/")
                    .add_header("accept", accept, true)
                    .send(&service)
                    .await;
                assert_eq!(
                    res.status_code,
                    Some(expected),
                    "{accept}, {entries}, {bytes}"
                );
                let body = res.take_string().await.unwrap();
                if expected == StatusCode::OK {
                    assert!(body.contains("visible"));
                    assert!(!body.contains(".hidden"));
                    if accept == "application/json" {
                        serde_json::from_str::<serde_json::Value>(&body).unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn listing_output_limit_counts_encoded_bytes_exactly() {
        let root = tempfile::tempdir().unwrap();
        let metadata = std::fs::metadata(root.path()).unwrap();
        let info = CurrentInfo::new(
            "雪&<".into(),
            vec![FileInfo::new("a&雪".into(), &metadata)],
            vec![],
        );
        for render in [
            super::list_text,
            super::list_json,
            super::list_xml,
            super::list_html,
        ] {
            let full = render(&info, usize::MAX).unwrap();
            assert_eq!(render(&info, full.len()).unwrap(), full);
            assert!(render(&info, full.len() - 1).is_none());
            assert!(render(&info, 0).is_none());
        }
    }

    #[tokio::test]
    async fn directory_redirect_cannot_change_authority_after_path_normalization() {
        use salvo_core::http::StatusCode;
        use salvo_core::http::header::LOCATION;
        use salvo_core::{Depot, FlowCtrl, Handler, Request, Response};

        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("assets")).unwrap();
        let handler = super::StaticDir::new(root.path().to_path_buf());
        for prefix in ["", "http://trusted.example"] {
            let mut req = Request::new();
            *req.uri_mut() = format!("{prefix}//evil.example/../assets?download=1")
                .parse()
                .unwrap();
            let mut res = Response::new();
            handler
                .handle(
                    &mut req,
                    &mut Depot::new(),
                    &mut res,
                    &mut FlowCtrl::new(vec![]),
                )
                .await;
            assert_eq!(res.status_code, Some(StatusCode::FOUND));
            assert_eq!(
                res.headers()[LOCATION],
                "/.//evil.example/../assets/?download=1"
            );
        }
    }

    #[test]
    fn test_list_html_escapes_visible_names() {
        // Names in the listing are attacker-influenced only when the served
        // directory is writable by untrusted parties, but the text nodes must be
        // entity-escaped regardless — percent-encoding is a URL escaper, not an
        // HTML one. (Names here need not be creatable on every filesystem; the
        // renderer takes them as plain strings.)
        let temp = tempfile::tempdir().expect("create temp dir");
        let file = temp.path().join("probe");
        std::fs::write(&file, b"x").expect("write file");
        let metadata = std::fs::metadata(&file).expect("metadata");

        let files = vec![
            FileInfo::new("a&b'<c>.txt".to_owned(), &metadata),
            FileInfo::new("a?b#c%20.txt".to_owned(), &metadata),
        ];
        let dirs = vec![DirInfo::new(r#"d"ir&"#.to_owned(), &metadata)];
        let html = list_html(
            &CurrentInfo::new("pa&th".to_owned(), files, dirs),
            usize::MAX,
        )
        .unwrap();

        assert!(html.contains(r#"href="./a%3Fb%23c%2520.txt""#));
        assert!(html.contains("a?b#c%20.txt"));
        // Visible text is entity-escaped...
        assert!(html.contains("a&amp;b&apos;&lt;c&gt;.txt"));
        assert!(html.contains("d&quot;ir&amp;"));
        assert!(html.contains("<title>pa&amp;th</title>"));
        // ...and the raw markup-significant name never appears anywhere.
        assert!(!html.contains("<c>.txt"));
    }

    #[tokio::test]
    async fn test_convert_bytes_to_units() {
        assert_eq!("94.03 MB", human_size(98595176)); // 98.59 MB

        let unit = 1024;
        assert_eq!("1 KB", human_size(unit));
        assert_eq!("1023 B", human_size(unit - 1));

        assert_eq!("1 MB", human_size(unit * unit));
        assert_eq!("1 MB", human_size(unit * unit - 1));
        assert_eq!("1023.99 KB", human_size(unit * unit - 10));

        assert_eq!("1 GB", human_size(unit * unit * unit));
        assert_eq!("1 GB", human_size(unit * unit * unit - 1));

        assert_eq!("1 TB", human_size(unit * unit * unit * unit));
        assert_eq!("1 TB", human_size(unit * unit * unit * unit - 1));

        assert_eq!("1 PB", human_size(unit * unit * unit * unit * unit));
        assert_eq!("1 PB", human_size(unit * unit * unit * unit * unit - 1));
    }

    #[test]
    fn test_xml_escape() {
        assert_eq!(
            xml_escape(r#"<script a="b">'&</script>"#),
            "&lt;script a=&quot;b&quot;&gt;&apos;&amp;&lt;/script&gt;"
        );
    }

    #[test]
    fn test_fallback_path_must_stay_relative() {
        assert!(is_safe_relative_path("index.html"));
        assert!(is_safe_relative_path("./spa/index.html"));
        assert!(!is_safe_relative_path("../secret.html"));
        assert!(!is_safe_relative_path("spa/../../secret.html"));
        assert!(!is_safe_relative_path("/var/www/index.html"));
    }

    #[tokio::test]
    async fn untrusted_files_mode_forces_attachment_sandbox_csp_and_skips_index_defaults() {
        use salvo_core::Service;
        use salvo_core::routing::Router;
        use salvo_core::test::TestClient;

        use super::{StaticDir, StatusCode, http};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<script>alert(1)</script>").unwrap();

        let static_dir = StaticDir::new(dir.path().to_path_buf())
            .defaults("index.html")
            .disposition_type("inline")
            .use_content_type_options(false)
            .untrusted_files(true);
        let service = Service::new(Router::with_path("uploads/{**}").get(static_dir));

        // Direct HTML file download is forced to `attachment` + `CSP: sandbox` + `nosniff`.
        let file_res = TestClient::get("http://localhost/uploads/index.html")
            .send(&service)
            .await;
        assert_eq!(file_res.status_code, Some(StatusCode::OK));
        let cd = file_res
            .headers()
            .get(http::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(cd.starts_with("attachment"), "cd={cd}");
        assert_eq!(
            file_res
                .headers()
                .get(http::header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("sandbox")
        );
        assert_eq!(
            file_res
                .headers()
                .get(http::header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        // Directory request does not auto-serve `defaults("index.html")`.
        let dir_res = TestClient::get("http://localhost/uploads/")
            .send(&service)
            .await;
        assert_eq!(dir_res.status_code, Some(StatusCode::NOT_FOUND));
    }

    #[tokio::test]
    async fn unicode_case_folding_lookalike_extensions_do_not_infer_active_mime_types() {
        use salvo_core::prelude::*;
        use salvo_core::test::TestClient;

        use super::{StaticDir, StatusCode, http};

        let dir = tempfile::tempdir().unwrap();
        // `\u{017f}` (Latin small letter long s) folds to `'s'` under Unicode case folding.
        std::fs::write(
            dir.path().join("payload.\u{017f}html"),
            "<script>alert(1)</script>",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("icon.\u{017f}vg"),
            "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        )
        .unwrap();

        let service = Service::new(
            Router::with_path("files/{**}").get(StaticDir::new(dir.path().to_path_buf())),
        );

        for url in [
            "http://localhost/files/payload.%C5%BFhtml",
            "http://localhost/files/icon.%C5%BFvg",
        ] {
            let res = TestClient::get(url).send(&service).await;
            assert_eq!(res.status_code, Some(StatusCode::OK), "url={url}");
            let ct = res
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            assert!(
                !ct.starts_with("text/html") && !ct.starts_with("image/svg+xml"),
                "Unicode lookalike extension must not infer active media type ({ct}) for {url}"
            );
        }
    }
}
