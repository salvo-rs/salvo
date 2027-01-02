//! Form parse module.
#[cfg(feature = "multipart")]
use std::ffi::OsStr;
#[cfg(feature = "multipart")]
use std::io::Write;
#[cfg(feature = "multipart")]
use std::path::{Path, PathBuf};
#[cfg(feature = "multipart")]
use std::sync::Arc;
#[cfg(feature = "multipart")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "multipart")]
use base64::engine::Engine;
#[cfg(feature = "multipart")]
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
#[cfg(feature = "multipart")]
use bytes::Bytes;
#[cfg(feature = "multipart")]
use futures_util::stream::{Stream, TryStream, TryStreamExt};
#[cfg(feature = "multipart")]
use mime::Mime;
use multimap::MultiMap;
#[cfg(feature = "multipart")]
use multra::{Constraints, Field, Multipart, SizeLimit};
#[cfg(feature = "multipart")]
use rand::TryRng;
#[cfg(feature = "multipart")]
use rand::rngs::SysRng;
#[cfg(feature = "multipart")]
use tempfile::Builder;

#[cfg(feature = "multipart")]
use crate::http::ParseError;
#[cfg(feature = "multipart")]
use crate::http::header::{CONTENT_TYPE, HeaderMap};
use crate::{Depot, FlowCtrl, Handler, Request, Response, async_trait};

const DEFAULT_MAX_PART_HEADERS: usize = 32;
const DEFAULT_MAX_FIELD_SIZE: usize = 1024 * 1024;
const DEFAULT_MAX_FIELDS_SIZE: usize = 2 * 1024 * 1024;
const DEFAULT_MAX_URLENCODED_FIELDS: usize = 2_048;

/// Limits on the number of multipart parts, files, per-part headers, and in-memory
/// text-field byte sizes parsed by [`Request::form_data`].
///
/// Defaults to 128 parts in total (including unnamed parts), 32 file parts,
/// 32 raw header lines per part, 1 MiB per non-file text field, and 2 MiB across
/// all non-file text fields combined. Setting `max_parts` or `max_files` to zero rejects
/// every part of that kind; setting `max_part_headers` to zero rejects any part
/// carrying one or more header lines (allowing headerless anonymous parts only);
/// setting `max_field_size` or `max_fields_size` to zero allows empty text fields only.
/// Disk-streamed file parts (`filename="..."`) are governed by the overall request body
/// byte limit rather than `max_field_size` / `max_fields_size`. URL-encoded forms are
/// governed by the request byte limit only.
///
/// This type also implements [`Handler`]. Install it before the first form read
/// to customize a route, or use [`Request::set_form_limits`] inside a handler.
/// Cached forms are checked against the current count limits. Direct calls to
/// [`FilePart::create`] are outside these request-level limits.
///
/// ```
/// use salvo_core::Router;
/// use salvo_core::http::form::FormLimits;
///
/// let uploads = Router::with_path("uploads").hoop(
///     FormLimits::new()
///         .max_parts(256)
///         .max_files(64)
///         .max_part_headers(16)
///         .max_field_size(512 * 1024)
///         .max_fields_size(2 * 1024 * 1024),
/// );
/// # let _ = uploads;
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct FormLimits {
    /// Maximum total number of multipart parts, including file and unnamed parts.
    pub max_parts: usize,
    /// Maximum number of multipart parts with a filename, including empty files.
    pub max_files: usize,
    /// Maximum number of raw HTTP header lines permitted on any individual multipart part.
    pub max_part_headers: usize,
    /// Maximum byte size (both raw wire bytes and decoded UTF-8 bytes) of any single
    /// non-file multipart text field.
    pub max_field_size: usize,
    /// Maximum cumulative byte size (both raw wire bytes and decoded UTF-8 bytes)
    /// across all non-file multipart text fields in a request.
    pub max_fields_size: usize,
    /// Maximum number of key-value pairs parsed from an `application/x-www-form-urlencoded`
    /// request body.
    pub max_urlencoded_fields: usize,
}

impl Default for FormLimits {
    fn default() -> Self {
        Self::new()
    }
}

impl FormLimits {
    /// Creates the default limits: 128 parts, 32 files, 32 headers per part,
    /// 1 MiB per text field, and 2 MiB total text fields.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_parts: 128,
            max_files: 32,
            max_part_headers: DEFAULT_MAX_PART_HEADERS,
            max_field_size: DEFAULT_MAX_FIELD_SIZE,
            max_fields_size: DEFAULT_MAX_FIELDS_SIZE,
            max_urlencoded_fields: DEFAULT_MAX_URLENCODED_FIELDS,
        }
    }

    /// Sets the maximum total part count. Use `usize::MAX` to remove this bound.
    #[must_use]
    pub const fn max_parts(mut self, max_parts: usize) -> Self {
        self.max_parts = max_parts;
        self
    }

    /// Sets the maximum file count. Use `usize::MAX` to remove this bound.
    #[must_use]
    pub const fn max_files(mut self, max_files: usize) -> Self {
        self.max_files = max_files;
        self
    }

    /// Sets the maximum number of raw HTTP header lines permitted on any individual
    /// multipart part, counting duplicate header names separately and including
    /// unnamed parts.
    ///
    /// Passing `usize::MAX` removes the configured per-part header bound (subject to
    /// header byte limits and `HeaderMap` capacity), while `0` rejects any part
    /// carrying one or more header lines (allowing headerless anonymous parts only).
    #[must_use]
    pub const fn max_part_headers(mut self, max_part_headers: usize) -> Self {
        self.max_part_headers = max_part_headers;
        self
    }

    /// Sets the maximum byte size permitted for any single non-file multipart text
    /// field (enforced on both raw wire bytes and decoded UTF-8 string length).
    ///
    /// File parts (`filename="..."`) are streamed to disk and are unaffected by this
    /// bound. Use `usize::MAX` to remove this per-field bound.
    #[must_use]
    pub const fn max_field_size(mut self, max_field_size: usize) -> Self {
        self.max_field_size = max_field_size;
        self
    }

    /// Sets the maximum cumulative byte size permitted across all non-file multipart
    /// text fields in a single request (enforced on both raw wire bytes and decoded
    /// UTF-8 string length).
    ///
    /// File parts (`filename="..."`) are streamed to disk and are unaffected by this
    /// bound. Use `usize::MAX` to remove this cumulative bound.
    #[must_use]
    pub const fn max_fields_size(mut self, max_fields_size: usize) -> Self {
        self.max_fields_size = max_fields_size;
        self
    }

    /// Sets the maximum number of key-value pairs permitted in an
    /// `application/x-www-form-urlencoded` request body (defaults to `2_048`).
    ///
    /// Use `usize::MAX` to remove this count bound.
    #[must_use]
    pub const fn max_urlencoded_fields(mut self, max_urlencoded_fields: usize) -> Self {
        self.max_urlencoded_fields = max_urlencoded_fields;
        self
    }
}

#[async_trait]
impl Handler for FormLimits {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        _res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        req.set_form_limits(*self);
    }
}

/// The extracted text fields and uploaded files from a `multipart/form-data` request.
#[derive(Debug)]
#[non_exhaustive]
pub struct FormData {
    // The public maps omit unnamed parts and cannot reconstruct wire sizes.
    pub(crate) input_bytes: usize,
    pub(crate) parts: usize,
    pub(crate) file_parts: usize,
    pub(crate) max_part_headers: usize,
    pub(crate) urlencoded_fields: usize,
    /// Name-value pairs for plain text fields. Technically, these are form data parts with no
    /// filename specified in the part's `Content-Disposition`.
    pub fields: MultiMap<String, String>,
    /// Name-value pairs for temporary files. Technically, these are form data parts with a
    /// filename specified in the part's `Content-Disposition`.
    #[cfg(feature = "multipart")]
    #[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
    pub files: MultiMap<String, FilePart>,
    // Declared after `files` so `files` drop first and enqueue their unretained paths
    // into `SharedTempDir::pending_deletes` before `RequestTempGuard::drop` flushes
    // them in a single `spawn_blocking` job (without implementing `Drop` on `FormData`,
    // keeping `pub fields` and `pub files` movable out of `FormData`).
    #[cfg(feature = "multipart")]
    shared_temp_dir: Option<RequestTempGuard>,
}

impl FormData {
    /// Creates a new `FormData`.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            input_bytes: 0,
            parts: 0,
            file_parts: 0,
            max_part_headers: 0,
            urlencoded_fields: 0,
            fields: MultiMap::new(),
            #[cfg(feature = "multipart")]
            files: MultiMap::new(),
            #[cfg(feature = "multipart")]
            shared_temp_dir: None,
        }
    }

    pub(crate) fn from_urlencoded(
        bytes: &[u8],
        max_fields: usize,
    ) -> Result<Self, crate::http::ParseError> {
        let mut fields = MultiMap::new();
        let mut count = 0usize;
        for (k, v) in form_urlencoded::parse(bytes) {
            count = count.saturating_add(1);
            if count > max_fields {
                return Err(crate::http::ParseError::PayloadTooLarge);
            }
            fields.insert(k.into_owned(), v.into_owned());
        }
        Ok(Self {
            fields,
            input_bytes: bytes.len(),
            urlencoded_fields: count,
            ..Self::new()
        })
    }

    #[cfg(feature = "multipart")]
    pub(crate) async fn read<S, O, E>(
        headers: &HeaderMap,
        body: S,
        limits: FormLimits,
    ) -> Result<Self, ParseError>
    where
        S: Stream<Item = Result<O, E>> + Send,
        O: Into<Bytes> + 'static,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        Self::read_with_directory(headers, body, limits, temporary_directory).await
    }

    #[cfg(feature = "multipart")]
    async fn read_with_directory<S, O, E>(
        headers: &HeaderMap,
        body: S,
        limits: FormLimits,
        create_directory: impl Fn() -> std::io::Result<tempfile::TempDir> + Clone + Send + 'static,
    ) -> Result<Self, ParseError>
    where
        S: Stream<Item = Result<O, E>> + Send,
        O: Into<Bytes> + 'static,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let mut form_data = Self::new();
        let Some(boundary) = headers
            .get(CONTENT_TYPE)
            .and_then(|ct| ct.to_str().ok())
            .and_then(|ct| multra::parse_boundary(ct).ok())
        else {
            return Err(ParseError::InvalidContentType);
        };
        let size_limit = SizeLimit::new().whole_stream(u64::MAX).per_field(u64::MAX);
        let constraints = Constraints::new().size_limit(size_limit);
        let constraints = if limits.max_parts == usize::MAX {
            constraints.unlimited_fields()
        } else {
            constraints.max_fields(limits.max_parts)
        };
        let constraints = if limits.max_part_headers == usize::MAX {
            constraints.unlimited_headers()
        } else {
            constraints.max_headers(limits.max_part_headers)
        };
        let body = body.map_ok(|chunk| {
            let bytes: Bytes = chunk.into();
            form_data.input_bytes = form_data.input_bytes.saturating_add(bytes.len());
            bytes
        });
        let mut multipart = Multipart::with_constraints(body, boundary, constraints)
            .map_err(|_| ParseError::InvalidContentType)?;
        let mut text_fields_bytes: usize = 0;
        while let Some(mut field) = multipart.next_field().await? {
            let part_headers = field.raw_header_count();
            if part_headers > limits.max_part_headers {
                return Err(ParseError::PayloadTooLarge);
            }
            form_data.max_part_headers = form_data.max_part_headers.max(part_headers);
            form_data.parts += 1;
            if field.file_name().is_some() {
                if form_data.file_parts >= limits.max_files {
                    return Err(ParseError::PayloadTooLarge);
                }
                form_data.file_parts += 1;
            }
            if let Some(name) = field.name().map(|s| s.to_owned()) {
                if field.file_name().is_some() {
                    let (file_part, guard) = if let Some(guard) = &form_data.shared_temp_dir {
                        let part =
                            FilePart::create_in_shared_directory(&mut field, guard.shared_dir())
                                .await?;
                        (part, None)
                    } else {
                        let (part, shared_dir) = FilePart::create_with_shared_directory(
                            &mut field,
                            create_directory.clone(),
                            true,
                        )
                        .await?;
                        (part, Some(RequestTempGuard(Some(shared_dir))))
                    };
                    if let Some(guard) = guard {
                        form_data.shared_temp_dir = Some(guard);
                    }
                    form_data.files.insert(name, file_part);
                } else {
                    let remaining_budget = if limits.max_fields_size == usize::MAX {
                        usize::MAX
                    } else {
                        limits.max_fields_size.saturating_sub(text_fields_bytes)
                    };
                    let field_budget = limits.max_field_size.min(remaining_budget);
                    let collection_limit = if field_budget == usize::MAX {
                        u64::MAX
                    } else {
                        u64::try_from(field_budget).unwrap_or(u64::MAX)
                    };
                    let text = field.with_collection_limit(collection_limit).text().await?;
                    if limits.max_field_size != usize::MAX && text.len() > limits.max_field_size {
                        return Err(ParseError::PayloadTooLarge);
                    }
                    text_fields_bytes = text_fields_bytes.saturating_add(text.len());
                    if limits.max_fields_size != usize::MAX
                        && text_fields_bytes > limits.max_fields_size
                    {
                        return Err(ParseError::PayloadTooLarge);
                    }
                    form_data.fields.insert(name, text);
                }
            }
        }
        drop(multipart);
        Ok(form_data)
    }
}
impl Default for FormData {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}
cfg_feature! {
    #![feature = "multipart"]

#[derive(Clone, Debug)]
enum CachedContentType {
    Cached(Option<Mime>),
    Dirty,
}

/// A file that is to be inserted into a `multipart/*` or alternatively an uploaded file that
/// was received as part of `multipart/*` parsing.
#[derive(Clone, Debug)]
pub struct FilePart {
    name: Option<String>,
    /// The headers of the part
    headers: HeaderMap,
    content_type: CachedContentType,
    /// A temporary file containing the file content
    path: PathBuf,
    /// Optionally, the size of the file.  This is filled when multiparts are parsed, but is
    /// not necessary when they are generated.
    size: u64,
    // Cleanup belongs to the upload, rather than any particular FilePart clone.
    storage: Arc<TemporaryUpload>,
}

#[derive(Debug)]
struct SharedTempDir {
    path: PathBuf,
    has_retained_files: AtomicBool,
    batch_active: AtomicBool,
    cleaned_in_batch: AtomicBool,
    pending_deletes: std::sync::Mutex<Vec<PathBuf>>,
}

impl SharedTempDir {
    fn from_temp_dir(directory: tempfile::TempDir, batch_active: bool) -> Arc<Self> {
        Arc::new(Self {
            path: directory.keep(),
            has_retained_files: AtomicBool::new(false),
            batch_active: AtomicBool::new(batch_active),
            cleaned_in_batch: AtomicBool::new(false),
            pending_deletes: std::sync::Mutex::new(Vec::new()),
        })
    }
}

impl Drop for SharedTempDir {
    fn drop(&mut self) {
        let pending = std::mem::take(
            &mut *self
                .pending_deletes
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let remove_dir = !self.cleaned_in_batch.load(Ordering::Relaxed)
            && !self.has_retained_files.load(Ordering::Acquire);
        if pending.is_empty() && !remove_dir {
            return;
        }
        let path = self.path.clone();
        let cleanup = move || {
            for file in &pending {
                remove_temporary_upload_file(file);
            }
            if remove_dir {
                remove_temporary_upload_dir(&path);
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}

#[derive(Debug)]
struct RequestTempGuard(Option<Arc<SharedTempDir>>);

impl RequestTempGuard {
    fn shared_dir(&self) -> Arc<SharedTempDir> {
        Arc::clone(self.0.as_ref().expect("shared temp dir initialized"))
    }
}

impl Drop for RequestTempGuard {
    fn drop(&mut self) {
        let Some(dir) = self.0.take() else {
            return;
        };
        dir.batch_active.store(false, Ordering::Release);
        let mut paths = std::mem::take(
            &mut *dir
                .pending_deletes
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let is_last_owner = Arc::strong_count(&dir) == 1;
        if paths.is_empty() && (!is_last_owner || dir.has_retained_files.load(Ordering::Acquire)) {
            return;
        }
        let cleanup = move || {
            for path in &paths {
                remove_temporary_upload_file(path);
            }
            paths = std::mem::take(
                &mut *dir
                    .pending_deletes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            );
            for path in &paths {
                remove_temporary_upload_file(path);
            }
            finalize_shared_temp_dir(dir);
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}

#[derive(Debug)]
struct TemporaryUpload {
    path: PathBuf,
    temp_dir: Option<Arc<SharedTempDir>>,
    delete_on_drop: AtomicBool,
}

// Field order closes the file before releasing the cleanup guard. Keeping both
// in the blocking task also covers cancellation while a disk operation runs.
struct UploadWriter {
    file: std::fs::File,
    storage: Arc<TemporaryUpload>,
}
impl UploadWriter {
    async fn write_chunk(mut self, chunk: Bytes) -> Result<Self, ParseError> {
        tokio::task::spawn_blocking(move || -> std::io::Result<Self> {
            self.file.write_all(&chunk)?;
            Ok(self)
        })
        .await
        .map_err(ParseError::other)?
        .map_err(ParseError::other)
    }
}

impl FilePart {
    /// Get file name.
    #[inline]
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    /// Get file name mutable reference.
    #[inline]
    pub fn name_mut(&mut self) -> Option<&mut String> {
        self.name.as_mut()
    }
    /// Get headers.
    #[inline]
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }
    /// Get headers mutable reference.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        self.content_type = CachedContentType::Dirty;
        &mut self.headers
    }
    /// Get content type.
    #[inline]
    pub fn content_type(&self) -> Option<Mime> {
        match &self.content_type {
            CachedContentType::Cached(mime) => mime.clone(),
            CachedContentType::Dirty => self
                .headers
                .get(CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .and_then(|v| v.parse().ok()),
        }
    }
    /// Get file path.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &PathBuf {
        &self.path
    }
    /// Get file size.
    #[inline]
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }
    /// If you do not want the file on disk to be deleted when Self drops, call this
    /// function.  It will become your responsibility to clean up.
    ///
    /// This applies to all clones of this file part. Otherwise the file is removed
    /// after the last clone is dropped.
    #[inline]
    pub fn do_not_delete_on_drop(&mut self) {
        self.storage.delete_on_drop.store(false, Ordering::Release);
        if let Some(dir) = &self.storage.temp_dir {
            dir.has_retained_files.store(true, Ordering::Release);
        }
    }

    /// Create a new temporary FilePart (when created this way, the file will be
    /// deleted once the FilePart object goes out of scope).
    ///
    /// # Security
    ///
    /// This streams the entire field to a temporary file with **no size limit
    /// of its own** — it writes until the field ends. When the body is read for
    /// the first time through
    /// [`Request::form_data`](crate::http::Request::form_data) it is bounded by
    /// the request's secure-max-size limit (configurable via
    /// [`Request::set_secure_max_size`](crate::http::Request::set_secure_max_size),
    /// the [`set_global_secure_max_size`](crate::http::request::set_global_secure_max_size)
    /// default, or the `SecureMaxSize` middleware).
    ///
    /// Cached payloads are checked against the current size limit before parsing.
    /// When calling this function directly, bound the field stream before creating
    /// temporary files.
    pub async fn create<S>(field: &mut Field<'_, S>) -> Result<Self, ParseError>
    where
        S: TryStream,
        S::Ok: Into<Bytes>,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        Self::create_with_directory(field, temporary_directory).await
    }

    async fn create_with_directory<S>(
        field: &mut Field<'_, S>,
        create_directory: impl FnOnce() -> std::io::Result<tempfile::TempDir> + Send + 'static,
    ) -> Result<Self, ParseError>
    where
        S: TryStream,
        S::Ok: Into<Bytes>,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (part, _) = Self::create_with_shared_directory(field, create_directory, false).await?;
        Ok(part)
    }

    async fn create_with_shared_directory<S>(
        field: &mut Field<'_, S>,
        create_directory: impl FnOnce() -> std::io::Result<tempfile::TempDir> + Send + 'static,
        batch_active: bool,
    ) -> Result<(Self, Arc<SharedTempDir>), ParseError>
    where
        S: TryStream,
        S::Ok: Into<Bytes>,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        Self::create_inner(field, move || {
            create_directory().map(|dir| SharedTempDir::from_temp_dir(dir, batch_active))
        })
        .await
    }

    async fn create_in_shared_directory<S>(
        field: &mut Field<'_, S>,
        shared_dir: Arc<SharedTempDir>,
    ) -> Result<Self, ParseError>
    where
        S: TryStream,
        S::Ok: Into<Bytes>,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (part, _) = Self::create_inner(field, move || Ok(shared_dir)).await?;
        Ok(part)
    }

    async fn create_inner<S>(
        field: &mut Field<'_, S>,
        resolve_directory: impl FnOnce() -> std::io::Result<Arc<SharedTempDir>> + Send + 'static,
    ) -> Result<(Self, Arc<SharedTempDir>), ParseError>
    where
        S: TryStream,
        S::Ok: Into<Bytes>,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let name = field.file_name().map(sanitize_upload_name);
        let extension = upload_extension(name.as_deref()).to_owned();
        let (mut writer, shared_dir) = tokio::task::spawn_blocking(
            move || -> std::io::Result<(UploadWriter, Arc<SharedTempDir>)> {
                let directory = resolve_directory()?;
                let path = directory
                    .path
                    .join(format!("{}.{}", text_nonce(), extension));
                let storage = Arc::new(TemporaryUpload {
                    path: path.clone(),
                    temp_dir: Some(Arc::clone(&directory)),
                    delete_on_drop: AtomicBool::new(true),
                });
                let file = std::fs::File::create(path)?;
                Ok((UploadWriter { file, storage }, directory))
            },
        )
        .await
        .map_err(ParseError::other)??;
        const WRITE_BUFFER_SIZE: usize = 64 * 1024;
        let mut buffered = Vec::new();
        let mut size = 0;
        while let Some(mut chunk) = field.chunk().await? {
            size += chunk.len() as u64;
            // Small transport fragments share one bounded payload buffer. If a
            // large fragment arrives, fill the pending buffer and pass its rest
            // directly to the disk task without copying the whole fragment.
            if !buffered.is_empty() {
                let remaining = WRITE_BUFFER_SIZE - buffered.len();
                if chunk.len() >= remaining {
                    buffered.extend_from_slice(&chunk.split_to(remaining));
                    writer = writer
                        .write_chunk(Bytes::from(std::mem::take(&mut buffered)))
                        .await?;
                }
            }
            if chunk.len() >= WRITE_BUFFER_SIZE {
                writer = writer.write_chunk(chunk).await?;
            } else {
                buffered.extend_from_slice(&chunk);
            }
        }
        let storage =
            tokio::task::spawn_blocking(move || -> std::io::Result<Arc<TemporaryUpload>> {
                writer.file.write_all(&buffered)?;
                let UploadWriter { file, storage } = writer;
                drop(file);
                Ok(storage)
            })
            .await
            .map_err(ParseError::other)??;
        let content_type = CachedContentType::Cached(field.content_type().cloned());
        Ok((
            Self {
                name,
                headers: field.headers().to_owned(),
                content_type,
                path: storage.path.clone(),
                size,
                storage,
            },
            shared_dir,
        ))
    }
}

fn sanitize_upload_name(raw: &str) -> String {
    const MAX_UPLOAD_FILENAME_BYTES: usize = 255;
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let filtered: String = leaf
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    let name = filtered.trim_end_matches([' ', '.']);
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    let mut sanitized = if name.is_empty() {
        "upload".to_owned()
    } else if reserved || name.starts_with('.') {
        format!("_{name}")
    } else {
        name.to_owned()
    };
    if sanitized.len() > MAX_UPLOAD_FILENAME_BYTES {
        let mut end = MAX_UPLOAD_FILENAME_BYTES;
        while !sanitized.is_char_boundary(end) {
            end -= 1;
        }
        sanitized.truncate(end);
        let trimmed_len = sanitized.trim_end_matches([' ', '.']).len();
        sanitized.truncate(trimmed_len);
        if sanitized.is_empty() {
            return "upload".to_owned();
        }
    }
    sanitized
}

fn upload_extension(name: Option<&str>) -> &str {
    name.and_then(|name| Path::new(name).extension().and_then(OsStr::to_str))
        // Leave room for the generated nonce and separator in a file component.
        .filter(|extension| extension.len() <= 200)
        .unwrap_or("unknown")
}

fn temporary_directory() -> std::io::Result<tempfile::TempDir> {
    Builder::new().prefix("salvo_http_multipart").tempdir()
}

fn remove_temporary_upload_file(path: &Path) {
    // Log warnings if cleanup fails to help identify potential disk space issues.
    if let Err(e) = std::fs::remove_file(path) {
        // Only log if the file still exists (ENOENT is expected if already cleaned up).
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                error = %e,
                path = %path.display(),
                "failed to remove temporary upload file"
            );
        }
    }
}

fn remove_temporary_upload_dir(temp_dir: &Path) {
    if let Err(e) = std::fs::remove_dir(temp_dir) {
        // Only log if directory still exists and is not empty.
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::debug!(
                error = %e,
                path = %temp_dir.display(),
                "failed to remove temporary upload directory"
            );
        }
    }
}

fn finalize_shared_temp_dir(temp_dir: Arc<SharedTempDir>) {
    if let Ok(dir) = Arc::try_unwrap(temp_dir) {
        let pending = std::mem::take(
            &mut *dir
                .pending_deletes
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for path in &pending {
            remove_temporary_upload_file(path);
        }
        dir.cleaned_in_batch.store(true, Ordering::Relaxed);
        if !dir.has_retained_files.load(Ordering::Acquire) {
            remove_temporary_upload_dir(&dir.path);
        }
    }
}

impl Drop for TemporaryUpload {
    fn drop(&mut self) {
        let temp_dir = self.temp_dir.take();
        let delete_file = self.delete_on_drop.load(Ordering::Acquire);
        if let Some(dir) = &temp_dir
            && dir.batch_active.load(Ordering::Acquire)
        {
            if delete_file {
                dir.pending_deletes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(self.path.clone());
            }
            if dir.batch_active.load(Ordering::Acquire) {
                return;
            }
            let reclaimed = std::mem::take(
                &mut *dir
                    .pending_deletes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            );
            if reclaimed.is_empty() {
                return;
            }
            let temp_dir = temp_dir.clone();
            let cleanup = move || {
                for path in &reclaimed {
                    remove_temporary_upload_file(path);
                }
                if let Some(dir) = temp_dir {
                    finalize_shared_temp_dir(dir);
                }
            };
            if tokio::runtime::Handle::try_current().is_ok() {
                tokio::task::spawn_blocking(cleanup);
            } else {
                cleanup();
            }
            return;
        }

        let is_last_dir_owner = temp_dir
            .as_ref()
            .is_some_and(|dir| Arc::strong_count(dir) == 1);
        if !delete_file && !is_last_dir_owner {
            return;
        }
        let path = self.path.clone();
        let cleanup = move || {
            if delete_file {
                remove_temporary_upload_file(&path);
            }
            if let Some(dir) = temp_dir {
                finalize_shared_temp_dir(dir);
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}

// Port from https://github.com/mikedilger/textnonce/blob/master/src/lib.rs
fn text_nonce() -> String {
    const BYTE_LEN: usize = 24;
    let mut raw = [0u8; BYTE_LEN];

    // First 12 bytes are derived from a monotonically advancing time source so
    // that nonce values issued within the same process tend to differ even on
    // RNG failure; the trailing 12 bytes are pure CSPRNG output. If the RNG
    // fails (extremely rare), we fall back to a wider time window so we still
    // emit a valid nonce instead of panicking.
    if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        raw[..4].copy_from_slice(&now.subsec_nanos().to_le_bytes());
        raw[4..12].copy_from_slice(&now.as_secs().to_le_bytes());
    }
    if SysRng.try_fill_bytes(&mut raw[12..]).is_err() {
        let micros = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or_default();
        raw[12..20].copy_from_slice(&micros.to_le_bytes());
        raw[20..].copy_from_slice(&micros.rotate_left(17).to_le_bytes()[..4]);
    }

    URL_SAFE_NO_PAD.encode(raw)
}
}

#[cfg(all(test, feature = "multipart"))]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn upload_names_avoid_reserved_components_and_oversized_suffixes() {
        for raw in [".", "..", " . ", "?.."] {
            assert_eq!(sanitize_upload_name(raw), "upload");
        }
        assert_eq!(sanitize_upload_name("coN.txt"), "_coN.txt");
        assert_eq!(sanitize_upload_name("lpt1.log"), "_lpt1.log");
        assert_eq!(sanitize_upload_name("compact.txt"), "compact.txt");
        assert_eq!(sanitize_upload_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_upload_name(".env"), "_.env");
        assert_eq!(sanitize_upload_name("/.htaccess"), "_.htaccess");
        let long_raw = format!("{}.txt", "字".repeat(200));
        let capped = sanitize_upload_name(&long_raw);
        assert!(capped.len() <= 255);
        assert!(!capped.is_empty());
        assert_eq!(upload_extension(Some("photo.jpg")), "jpg");
        let name = format!("x.{}", "字".repeat(100));
        assert_eq!(upload_extension(Some(&name)), "unknown");
    }

    #[tokio::test]
    async fn multipart_default_counts_reject_many_small_parts() {
        use crate::test::TestClient;

        for (parts, filename) in [(129, ""), (33, "; filename=\"x\"")] {
            let part =
                format!("--b\r\nContent-Disposition: form-data; name=\"f\"{filename}\r\n\r\n\r\n");
            let body = format!("{}--b--\r\n", part.repeat(parts));
            assert!(body.len() < 64 * 1024);
            let mut req = TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(body)
                .build();
            assert!(
                matches!(req.form_data().await, Err(ParseError::PayloadTooLarge)),
                "must reject {parts} multipart parts before the byte limit is reached"
            );
        }
    }

    fn multipart_request(parts: usize, files: usize) -> Request {
        let mut body = String::new();
        for index in 0..parts {
            let filename = if index < files {
                "; filename=\"x\""
            } else {
                ""
            };
            body.push_str(&format!(
                "--b\r\nContent-Disposition: form-data; name=\"f\"{filename}\r\n\r\n\r\n"
            ));
        }
        body.push_str("--b--\r\n");
        crate::test::TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(body)
            .build()
    }

    #[tokio::test]
    async fn multipart_count_boundaries_and_custom_limits() {
        for (parts, files, limits) in [
            (128, 0, FormLimits::default()),
            (32, 32, FormLimits::default()),
            (3, 2, FormLimits::new().max_parts(3).max_files(2)),
            (129, 0, FormLimits::new().max_parts(129)),
            (33, 33, FormLimits::new().max_files(33)),
            (1, 0, FormLimits::new().max_files(0)),
        ] {
            let mut req = multipart_request(parts, files);
            req.set_form_limits(limits);
            assert_eq!(req.form_limits(), limits);
            let form = req.form_data().await.unwrap();
            let count = form.files.get_vec("f").map_or(0, Vec::len)
                + form.fields.get_vec("f").map_or(0, Vec::len);
            assert_eq!(count, parts);
        }
        for (parts, files, limits) in [
            (4, 0, FormLimits::new().max_parts(3)),
            (3, 3, FormLimits::new().max_files(2)),
            (1, 0, FormLimits::new().max_parts(0)),
            (1, 1, FormLimits::new().max_files(0)),
        ] {
            let mut req = multipart_request(parts, files);
            req.set_form_limits(limits);
            assert!(matches!(
                req.form_data().await,
                Err(ParseError::PayloadTooLarge)
            ));
        }
    }

    #[tokio::test]
    async fn multipart_count_limits_cover_cached_payload_and_unnamed_parts() {
        let mut req = multipart_request(3, 0);
        req.payload().await.unwrap();
        req.set_form_limits(FormLimits::new().max_parts(2));
        assert!(matches!(
            req.form_data().await,
            Err(ParseError::PayloadTooLarge)
        ));

        let mut req = crate::test::TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body("--b\r\nContent-Disposition: form-data\r\n\r\na\r\n--b\r\nContent-Disposition: form-data\r\n\r\nb\r\n--b--\r\n")
            .build();
        req.set_form_limits(FormLimits::new().max_parts(1));
        assert!(matches!(
            req.form_data().await,
            Err(ParseError::PayloadTooLarge)
        ));

        let mut req = crate::test::TestClient::post("http://localhost/")
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .body("a=1&b=2")
            .build();
        req.set_form_limits(
            FormLimits::new()
                .max_parts(0)
                .max_files(0)
                .max_part_headers(0),
        );
        assert_eq!(req.form_data().await.unwrap().fields.len(), 2);
    }

    #[tokio::test]
    async fn default_max_part_headers_matches_multra_default() {
        assert_eq!(FormLimits::new().max_part_headers, DEFAULT_MAX_PART_HEADERS);

        let build_body = |header_count: usize| {
            let mut part = String::from("--b\r\nContent-Disposition: form-data; name=\"f\"\r\n");
            for idx in 1..header_count {
                part.push_str(&format!("X-Extra-{idx}: value\r\n"));
            }
            part.push_str("\r\nok\r\n--b--\r\n");
            part
        };

        let ok_stream = futures_util::stream::once(async move {
            Ok::<_, std::convert::Infallible>(Bytes::from(build_body(DEFAULT_MAX_PART_HEADERS)))
        });
        let mut ok_mp = Multipart::with_constraints(ok_stream, "b", Constraints::new()).unwrap();
        let field = ok_mp.next_field().await.unwrap().unwrap();
        assert_eq!(field.raw_header_count(), DEFAULT_MAX_PART_HEADERS);
        assert_eq!(field.text().await.unwrap(), "ok");
        assert!(ok_mp.next_field().await.unwrap().is_none());

        let err_stream = futures_util::stream::once(async move {
            Ok::<_, std::convert::Infallible>(Bytes::from(build_body(DEFAULT_MAX_PART_HEADERS + 1)))
        });
        let mut err_mp = Multipart::with_constraints(err_stream, "b", Constraints::new()).unwrap();
        assert_eq!(
            err_mp.next_field().await.unwrap_err(),
            multra::Error::HeaderCountExceeded {
                limit: DEFAULT_MAX_PART_HEADERS,
            }
        );
    }

    #[tokio::test]
    async fn multipart_part_header_limits_cover_exact_exceed_duplicates_anonymous_and_zero() {
        use crate::http::StatusCode;
        use crate::test::TestClient;

        #[crate::handler]
        async fn parse(req: &mut Request) -> Result<&'static str, ParseError> {
            req.form_data().await?;
            Ok("ok")
        }

        // 1. Exact limit vs exceed by one (HTTP 200 vs 413).
        let service = crate::Service::new(
            crate::Router::new()
                .hoop(FormLimits::new().max_part_headers(3))
                .post(parse),
        );
        let exact_body = concat!(
            "--b\r\n",
            "Content-Disposition: form-data; name=\"f\"\r\n",
            "X-One: 1\r\n",
            "X-Two: 2\r\n",
            "\r\nvalue\r\n",
            "--b--\r\n",
        );
        let exceed_body = concat!(
            "--b\r\n",
            "Content-Disposition: form-data; name=\"f\"\r\n",
            "X-One: 1\r\n",
            "X-Two: 2\r\n",
            "X-Three: 3\r\n",
            "\r\nvalue\r\n",
            "--b--\r\n",
        );
        let res = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(exact_body)
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));

        let res = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(exceed_body)
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::PAYLOAD_TOO_LARGE));

        // 2. Duplicate header names count each raw header line separately (4 raw lines, 2 keys).
        let dup_body = concat!(
            "--b\r\n",
            "Content-Disposition: form-data; name=\"f\"\r\n",
            "X-Tag: a\r\n",
            "X-Tag: b\r\n",
            "X-Tag: c\r\n",
            "\r\nval\r\n",
            "--b--\r\n",
        );
        let dup_service_ok = crate::Service::new(
            crate::Router::new()
                .hoop(FormLimits::new().max_part_headers(4))
                .post(parse),
        );
        let dup_service_reject = crate::Service::new(
            crate::Router::new()
                .hoop(FormLimits::new().max_part_headers(3))
                .post(parse),
        );
        assert_eq!(
            TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(dup_body)
                .send(&dup_service_ok)
                .await
                .status_code,
            Some(StatusCode::OK)
        );
        assert_eq!(
            TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(dup_body)
                .send(&dup_service_reject)
                .await
                .status_code,
            Some(StatusCode::PAYLOAD_TOO_LARGE)
        );

        // 3. Anonymous (unnamed) parts are enforced during initial parse and recorded in FormData.
        let anon_body = concat!(
            "--b\r\n",
            "Content-Disposition: form-data\r\n",
            "X-Anon-1: 1\r\n",
            "X-Anon-2: 2\r\n",
            "\r\nanon\r\n",
            "--b\r\n",
            "Content-Disposition: form-data; name=\"named\"\r\n",
            "\r\nkept\r\n",
            "--b--\r\n",
        );
        let anon_reject_service = crate::Service::new(
            crate::Router::new()
                .hoop(FormLimits::new().max_part_headers(2))
                .post(parse),
        );
        assert_eq!(
            TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(anon_body)
                .send(&anon_reject_service)
                .await
                .status_code,
            Some(StatusCode::PAYLOAD_TOO_LARGE)
        );

        let mut req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(anon_body)
            .build();
        req.set_form_limits(FormLimits::new().max_part_headers(5));
        let form = req.form_data().await.unwrap();
        assert_eq!(form.fields.len(), 1);
        assert_eq!(form.max_part_headers, 3);
        req.set_form_limits(FormLimits::new().max_part_headers(2));
        assert!(matches!(
            req.form_data().await,
            Err(ParseError::PayloadTooLarge)
        ));

        // 4. Zero limit accepts headerless anonymous parts and rejects 1-header parts with 413;
        //    usize::MAX removes the configured header count bound (> 32 headers allowed).
        let zero_service = crate::Service::new(
            crate::Router::new()
                .hoop(FormLimits::new().max_part_headers(0))
                .post(parse),
        );
        assert_eq!(
            TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body("--b\r\n\r\nheaderless\r\n--b--\r\n")
                .send(&zero_service)
                .await
                .status_code,
            Some(StatusCode::OK)
        );
        assert_eq!(
            TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body("--b\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\nv\r\n--b--\r\n")
                .send(&zero_service)
                .await
                .status_code,
            Some(StatusCode::PAYLOAD_TOO_LARGE)
        );

        let mut many_headers_body =
            String::from("--b\r\nContent-Disposition: form-data; name=\"f\"\r\n");
        for idx in 0..40 {
            many_headers_body.push_str(&format!("X-Custom-{idx}: {idx}\r\n"));
        }
        many_headers_body.push_str("\r\nhello\r\n--b--\r\n");

        let mut default_req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(many_headers_body.clone())
            .build();
        assert!(matches!(
            default_req.form_data().await,
            Err(ParseError::PayloadTooLarge)
        ));

        let mut unlimited_req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(many_headers_body)
            .build();
        unlimited_req.set_form_limits(FormLimits::new().max_part_headers(usize::MAX));
        let form = unlimited_req.form_data().await.unwrap();
        assert_eq!(form.max_part_headers, 41);
        assert_eq!(form.fields.get("f").map(String::as_str), Some("hello"));
    }

    #[tokio::test]
    async fn multipart_malformed_part_headers_return_400_not_413() {
        use crate::http::StatusCode;
        use crate::test::TestClient;

        #[crate::handler]
        async fn parse(req: &mut Request) -> Result<&'static str, ParseError> {
            req.form_data().await?;
            Ok("ok")
        }

        let service = crate::Service::new(
            crate::Router::new()
                .hoop(FormLimits::new().max_part_headers(8))
                .post(parse),
        );

        for malformed_body in [
            "--b\r\nBad Header Name: val\r\n\r\nbody\r\n--b--\r\n",
            "--b\r\nNotAHeaderLine\r\n\r\nbody\r\n--b--\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"f\"\r\nContent-Disposition: form-data; name=\"g\"\r\n\r\nbody\r\n--b--\r\n",
        ] {
            let mut req = TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(malformed_body)
                .build();
            req.set_form_limits(FormLimits::new().max_part_headers(8));
            let err = req.form_data().await.unwrap_err();
            assert!(
                !matches!(err, ParseError::PayloadTooLarge),
                "malformed header must not report PayloadTooLarge: {err:?}"
            );

            let res = TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(malformed_body)
                .send(&service)
                .await;
            assert_eq!(
                res.status_code,
                Some(StatusCode::BAD_REQUEST),
                "malformed body should map to 400: {malformed_body:?}"
            );
        }
    }

    #[tokio::test]
    async fn multipart_part_header_overflow_cleans_up_earlier_uploaded_temp_files() {
        use std::sync::atomic::AtomicUsize;

        use http_body_util::BodyExt;

        for second_part in [
            "--b\r\nContent-Disposition: form-data; name=\"second\"; filename=\"b.bin\"\r\nX-1: 1\r\nX-2: 2\r\n\r\nsecond\r\n--b--\r\n",
            "--b\r\nContent-Disposition: form-data\r\nX-1: 1\r\nX-2: 2\r\n\r\nanon\r\n--b--\r\n",
        ] {
            let root = Builder::new().tempdir().unwrap();
            let root_path = root.path().to_owned();
            let created = Arc::new(AtomicUsize::new(0));
            let count = created.clone();

            let body = format!(
                "--b\r\nContent-Disposition: form-data; name=\"first\"; filename=\"a.bin\"\r\nContent-Type: application/octet-stream\r\n\r\nfirst-file-bytes\r\n{second_part}"
            );
            let mut req = crate::test::TestClient::post("http://localhost/")
                .add_header("content-type", "multipart/form-data; boundary=b", true)
                .body(body)
                .build();
            let headers = req.headers().clone();
            let result = FormData::read_with_directory(
                &headers,
                req.take_body().into_data_stream(),
                FormLimits::new().max_part_headers(2),
                move || {
                    count.fetch_add(1, Ordering::Relaxed);
                    Builder::new().tempdir_in(&root_path)
                },
            )
            .await;

            assert!(matches!(result, Err(ParseError::PayloadTooLarge)));
            assert_eq!(created.load(Ordering::Relaxed), 1);
            wait_until(|| std::fs::read_dir(root.path()).unwrap().next().is_none()).await;
        }
    }

    #[tokio::test]
    async fn multipart_count_middleware_returns_413() {
        #[crate::handler]
        async fn parse(req: &mut Request) -> Result<&'static str, ParseError> {
            req.form_data().await?;
            Ok("ok")
        }
        let router = crate::Router::new()
            .hoop(FormLimits::new().max_parts(1).max_files(0))
            .post(parse);
        let service = crate::Service::new(router);
        for (parts, files, status) in [
            (1, 0, crate::http::StatusCode::OK),
            (2, 0, crate::http::StatusCode::PAYLOAD_TOO_LARGE),
            (1, 1, crate::http::StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let response = service.handle(multipart_request(parts, files)).await;
            assert_eq!(response.status_code, Some(status));
        }
    }

    #[tokio::test]
    async fn multipart_count_overflow_rejects_before_creation_and_cleans_previous_files() {
        use std::sync::atomic::AtomicUsize;

        use http_body_util::BodyExt;

        for limits in [
            FormLimits::new().max_parts(1),
            FormLimits::new().max_files(1),
        ] {
            let root = Builder::new().tempdir().unwrap();
            let root_path = root.path().to_owned();
            let created = Arc::new(AtomicUsize::new(0));
            let count = created.clone();
            let mut req = multipart_request(2, 2);
            let headers = req.headers().clone();
            let result = FormData::read_with_directory(
                &headers,
                req.take_body().into_data_stream(),
                limits,
                move || {
                    count.fetch_add(1, Ordering::Relaxed);
                    Builder::new().tempdir_in(&root_path)
                },
            )
            .await;
            assert!(matches!(result, Err(ParseError::PayloadTooLarge)));
            assert_eq!(created.load(Ordering::Relaxed), 1);
            wait_until(|| std::fs::read_dir(root.path()).unwrap().next().is_none()).await;
        }
    }

    #[tokio::test]
    async fn cancelling_multipart_parse_cleans_accumulated_files() {
        use std::sync::atomic::AtomicUsize;

        let root = Builder::new().tempdir().unwrap();
        let root_path = root.path().to_owned();
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender.send(Ok::<_, std::io::Error>(Bytes::from_static(
            b"--b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"x\"\r\n\r\ndata\r\n--b\r\nContent-Disposition: form-data; name=\"pending\"; filename=\"y\"\r\n\r\nwaiting",
        ))).await.unwrap();
        let created = Arc::new(AtomicUsize::new(0));
        let count = created.clone();
        let shared_directory = Arc::new(std::sync::Mutex::new(None::<PathBuf>));
        let shared = shared_directory.clone();
        let stream = futures_util::stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|frame| (frame, receiver))
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            "multipart/form-data; boundary=b".parse().unwrap(),
        );
        let mut parse = Box::pin(FormData::read_with_directory(
            &headers,
            stream,
            FormLimits::default(),
            move || {
                let directory = Builder::new().tempdir_in(&root_path)?;
                assert_eq!(
                    count.fetch_add(1, Ordering::Relaxed),
                    0,
                    "all files in a request share one TempDir"
                );
                *shared.lock().unwrap() = Some(directory.path().to_owned());
                Ok(directory)
            },
        ));
        tokio::select! {
            result = &mut parse => panic!("multipart parse finished before stream ended: {result:?}"),
            _ = wait_until(|| {
                shared_directory
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|dir| std::fs::read_dir(dir).ok())
                    .is_some_and(|entries| entries.count() == 2)
            }) => {}
        }
        assert_eq!(created.load(Ordering::Relaxed), 1);
        let directory = shared_directory.lock().unwrap().clone().unwrap();
        let files = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|p| std::fs::read(p).unwrap() == b"data"));
        drop(parse);
        drop(sender);
        wait_until(|| std::fs::read_dir(root.path()).unwrap().next().is_none()).await;
    }

    fn file_part_in(root: &Path) -> FilePart {
        let shared_dir =
            SharedTempDir::from_temp_dir(Builder::new().tempdir_in(root).unwrap(), false);
        let path = shared_dir.path.join("upload.tmp");
        std::fs::write(&path, b"data").unwrap();
        FilePart {
            name: None,
            headers: HeaderMap::new(),
            content_type: CachedContentType::Cached(None),
            path: path.clone(),
            size: 4,
            storage: Arc::new(TemporaryUpload {
                path,
                temp_dir: Some(shared_dir),
                delete_on_drop: AtomicBool::new(true),
            }),
        }
    }

    #[tokio::test]
    async fn multipart_limits_map_to_413_at_every_read_stage() {
        use http_body_util::StreamBody;

        use crate::http::body::{Frame, ReqBody};
        use crate::test::TestClient;
        use crate::{Depot, Response, Writer};

        for file in [false, true] {
            let filename = if file {
                "; filename=\"upload.txt\""
            } else {
                ""
            };
            let first =
                format!("--b\r\nContent-Disposition: form-data; name=\"data\"{filename}\r\n\r\n");
            let second = "x".repeat(100);
            let third =
                "\r\n--b\r\nContent-Disposition: form-data; name=\"next\"\r\n\r\nnext\r\n--b--\r\n";
            // Fail in the first header, field contents, and next field header.
            for limit in [
                first.len() - 1,
                first.len() + 10,
                first.len() + second.len() + 10,
            ] {
                let frames = [first.clone(), second.clone(), third.to_owned()]
                    .into_iter()
                    .map(|chunk| Ok::<_, crate::BoxedError>(Frame::data(Bytes::from(chunk))));
                let body = ReqBody::Boxed {
                    inner: Box::pin(StreamBody::new(futures_util::stream::iter(frames))),
                    fuse_config: None,
                };
                let mut req = TestClient::post("http://localhost/")
                    .add_header("content-type", "multipart/form-data; boundary=b", true)
                    .body(body)
                    .build();
                req.set_secure_max_size(limit);
                let error = req.form_data().await.unwrap_err();
                assert!(
                    matches!(error, ParseError::PayloadTooLarge),
                    "file={file}, limit={limit}: {error:?}"
                );
                let mut response = Response::default();
                error
                    .write(&mut req, &mut Depot::new(), &mut response)
                    .await;
                assert_eq!(
                    response.status_code,
                    Some(crate::http::StatusCode::PAYLOAD_TOO_LARGE)
                );
            }
        }
    }

    #[tokio::test]
    async fn wrapped_multipart_limit_cleans_up_partial_file() {
        use http_body_util::{BodyExt, Full, Limited};
        let limit_error = Limited::new(Full::new(Bytes::from_static(b"large")), 1)
            .collect()
            .await
            .unwrap_err();
        let root = Builder::new().tempdir().unwrap();
        let root_path = root.path().to_owned();
        let stream = futures_util::stream::iter([
            Ok(Bytes::from_static(b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"upload.txt\"\r\n\r\npartial")),
            Err(std::io::Error::other(limit_error)),
        ]);
        let mut multipart = Multipart::new(stream, "b").unwrap();
        let mut field = multipart.next_field().await.unwrap().unwrap();
        let error = FilePart::create_with_directory(&mut field, move || {
            Builder::new().tempdir_in(root_path)
        })
        .await
        .unwrap_err();
        assert!(matches!(error, ParseError::PayloadTooLarge));
        wait_until(|| std::fs::read_dir(root.path()).unwrap().next().is_none()).await;
        assert!(matches!(
            ParseError::from(multra::Error::IncompleteStream),
            ParseError::Multer(_)
        ));
    }

    #[test]
    fn file_part_drop_removes_temp_files_without_tokio_runtime() {
        let root = Builder::new().tempdir().unwrap();
        let file_part = file_part_in(root.path());
        let path = file_part.path().clone();
        let temp_dir = path.parent().unwrap().to_owned();
        drop(file_part);

        assert!(!path.exists());
        assert!(!temp_dir.exists());
    }

    #[test]
    fn file_part_clones_keep_upload_until_last_owner_drops() {
        let root = Builder::new().tempdir().unwrap();
        let file_part = file_part_in(root.path());
        let path = file_part.path().clone();
        let retained = file_part.clone();
        drop(file_part.clone());
        assert_eq!(std::fs::read(&path).unwrap(), b"data");
        drop(file_part);
        assert_eq!(std::fs::read(retained.path()).unwrap(), b"data");
        drop(retained);
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn retaining_file_part_disables_cleanup_for_all_clones() {
        let root = Builder::new().tempdir().unwrap();
        let file_part = file_part_in(root.path());
        let path = file_part.path().clone();
        let mut retained = file_part.clone();
        retained.do_not_delete_on_drop();
        drop(retained);
        drop(file_part);
        assert_eq!(std::fs::read(path).unwrap(), b"data");
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("temporary upload did not reach expected state");
    }

    fn contains_upload_file(root: &Path, minimum_length: u64) -> bool {
        std::fs::read_dir(root).unwrap().any(|directory| {
            std::fs::read_dir(directory.unwrap().path())
                .unwrap()
                .any(|file| {
                    // Query the open file rather than the directory entry: Windows can
                    // cache the entry's length until the writing handle closes.
                    std::fs::File::open(file.unwrap().path())
                        .unwrap()
                        .metadata()
                        .unwrap()
                        .len()
                        >= minimum_length
                })
        })
    }

    #[tokio::test]
    async fn failed_or_cancelled_multipart_write_removes_partial_upload() {
        for (cancel, written) in [(false, false), (true, false), (false, true), (true, true)] {
            let root = Builder::new().tempdir().unwrap();
            let root_path = root.path().to_owned();
            let (sender, receiver) = tokio::sync::mpsc::channel(1);
            let mut initial = b"--boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\r\n".to_vec();
            // Exercise cancellation both before a buffered tail is written and
            // after a large fragment has reached the temporary file.
            initial.extend(std::iter::repeat_n(
                b'x',
                if written { 128 * 1024 } else { 16 },
            ));
            sender
                .send(Ok::<_, std::io::Error>(Bytes::from(initial)))
                .await
                .unwrap();
            let stream = futures_util::stream::unfold(receiver, |mut receiver| async {
                receiver.recv().await.map(|frame| (frame, receiver))
            });
            let mut multipart = Multipart::new(stream, "boundary").unwrap();
            let mut field = multipart.next_field().await.unwrap().unwrap();
            let mut create = Box::pin(FilePart::create_with_directory(&mut field, move || {
                Builder::new().tempdir_in(root_path)
            }));
            tokio::select! {
                result = &mut create => panic!("upload finished before source ended: {result:?}"),
                _ = wait_until(|| contains_upload_file(root.path(), u64::from(written))) => {}
            }
            if cancel {
                drop(create);
            } else {
                sender
                    .send(Err(std::io::Error::other("client disconnected")))
                    .await
                    .unwrap();
                assert!(create.await.is_err());
            }
            wait_until(|| std::fs::read_dir(root.path()).unwrap().next().is_none()).await;
        }
    }

    #[tokio::test]
    async fn cancelled_blocking_operation_closes_file_before_cleanup() {
        let root = Builder::new().tempdir().unwrap();
        let file_part = file_part_in(root.path());
        let path = file_part.path().clone();
        let mut options = std::fs::OpenOptions::new();
        options.write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Windows must not delete the upload until this handle closes.
            options.share_mode(0);
        }
        let writer = UploadWriter {
            file: options.open(&path).unwrap(),
            storage: file_part.storage.clone(),
        };
        drop(file_part);
        let (started, start) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let operation = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            released.recv().unwrap();
            writer
        });
        start.await.unwrap();
        drop(operation);
        assert!(
            path.exists(),
            "the blocking operation still owns the upload"
        );
        release.send(()).unwrap();
        wait_until(|| std::fs::read_dir(root.path()).unwrap().next().is_none()).await;
    }

    #[tokio::test]
    async fn multipart_preamble_padding_and_early_part_count_limits_return_413() {
        use futures_util::StreamExt;

        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            "multipart/form-data; boundary=b".parse().unwrap(),
        );

        let oversized_preamble = vec![b'p'; 40 * 1024];
        let err = FormData::read(
            &headers,
            futures_util::stream::iter([Ok::<_, std::convert::Infallible>(Bytes::from(
                oversized_preamble,
            ))]),
            FormLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ParseError::PayloadTooLarge));

        let mut oversized_padding = b"--b".to_vec();
        oversized_padding.resize(oversized_padding.len() + 9 * 1024, b' ');
        let err = FormData::read(
            &headers,
            futures_util::stream::iter([Ok::<_, std::convert::Infallible>(Bytes::from(
                oversized_padding,
            ))]),
            FormLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ParseError::PayloadTooLarge));

        let excess_part_before_headers =
            futures_util::stream::iter([Ok::<_, std::convert::Infallible>(Bytes::from_static(
                b"--b\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nval\r\n--b\r\n",
            ))])
            .chain(futures_util::stream::pending());
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            FormData::read(
                &headers,
                excess_part_before_headers,
                FormLimits::new().max_parts(1),
            ),
        )
        .await
        .expect("max_parts must reject the second part before waiting for its headers")
        .unwrap_err();
        assert!(matches!(err, ParseError::PayloadTooLarge));

        let mut oversized_epilogue =
            b"--b\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nval\r\n--b--\r\n".to_vec();
        oversized_epilogue.resize(oversized_epilogue.len() + 40 * 1024, b'e');
        let err = FormData::read(
            &headers,
            futures_util::stream::iter([Ok::<_, std::convert::Infallible>(Bytes::from(
                oversized_epilogue,
            ))]),
            FormLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ParseError::PayloadTooLarge));
    }

    #[tokio::test]
    async fn multipart_allows_uploads_above_multra_default_caps_when_request_max_size_permits() {
        use http_body_util::StreamBody;

        use crate::http::body::{Frame, ReqBody};
        use crate::test::TestClient;

        // Exceed both multra 2.0's standalone 8 MiB per-field cap and 16 MiB
        // whole-stream cap while staying under the request's explicit max_size.
        let chunk = Bytes::from(vec![b'x'; 1024 * 1024]);
        let file_chunks = 17usize;
        let frames = std::iter::once(Bytes::from_static(
            b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"big.bin\"\r\n\r\n",
        ))
        .chain(std::iter::repeat_n(chunk, file_chunks))
        .chain(std::iter::once(Bytes::from_static(b"\r\n--b--\r\n")))
        .map(|bytes| Ok::<_, crate::BoxedError>(Frame::data(bytes)));

        let body = ReqBody::Boxed {
            inner: Box::pin(StreamBody::new(futures_util::stream::iter(frames))),
            fuse_config: None,
        };
        let mut req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(body)
            .build();
        req.set_form_limits(FormLimits::new().max_parts(usize::MAX));

        let form = req
            .form_data_max_size(18 * 1024 * 1024)
            .await
            .expect("upload permitted by form_data_max_size must not hit multra default caps");
        let uploaded = form.files.get("file").expect("uploaded file present");
        assert_eq!(uploaded.size(), (file_chunks * 1024 * 1024) as u64);
    }

    #[tokio::test]
    async fn multipart_uploads_share_one_temp_dir_and_cache_content_type() {
        use std::sync::atomic::AtomicUsize;

        use http_body_util::BodyExt;

        let root = Builder::new().tempdir().unwrap();
        let root_path = root.path().to_owned();
        let created = Arc::new(AtomicUsize::new(0));
        let count = created.clone();

        let body = concat!(
            "--b\r\nContent-Disposition: form-data; name=\"a\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\npng-bytes\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"b\"; filename=\"b.txt\"\r\nContent-Type: text/plain\r\n\r\nkeep-me\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"c\"; filename=\"c.bin\"\r\n\r\nraw-bytes\r\n",
            "--b--\r\n"
        );
        let mut req = crate::test::TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(body)
            .build();
        let headers = req.headers().clone();
        let mut form = FormData::read_with_directory(
            &headers,
            req.take_body().into_data_stream(),
            FormLimits::default(),
            move || {
                count.fetch_add(1, Ordering::Relaxed);
                Builder::new().tempdir_in(&root_path)
            },
        )
        .await
        .unwrap();

        assert_eq!(created.load(Ordering::Relaxed), 1);

        let mut file_a = form.files.get_mut("a").unwrap().clone();
        assert_eq!(file_a.content_type(), Some(mime::IMAGE_PNG));
        file_a
            .headers_mut()
            .insert(CONTENT_TYPE, "application/octet-stream".parse().unwrap());
        assert_eq!(file_a.content_type(), Some(mime::APPLICATION_OCTET_STREAM));
        drop(file_a);

        let path_a = form.files.get("a").unwrap().path().clone();
        let path_c = form.files.get("c").unwrap().path().clone();
        assert_eq!(form.files.get("c").unwrap().content_type(), None);
        let file_b = form.files.get_mut("b").unwrap();
        assert_eq!(file_b.content_type(), Some(mime::TEXT_PLAIN));
        let path_b = file_b.path().clone();
        assert_eq!(path_a.parent(), path_b.parent());
        assert_eq!(path_b.parent(), path_c.parent());

        // Retain file_b while allowing file_a and file_c to be cleaned in the single batch drop.
        file_b.do_not_delete_on_drop();
        drop(form);

        wait_until(|| !path_a.exists() && !path_c.exists()).await;
        assert_eq!(std::fs::read(&path_b).unwrap(), b"keep-me");
        std::fs::remove_file(&path_b).unwrap();
        std::fs::remove_dir(path_b.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn multipart_text_field_bounds_prevent_ram_exhaustion_while_allowing_large_file_uploads()
    {
        use http_body_util::StreamBody;

        use crate::http::body::{Frame, ReqBody};
        use crate::test::TestClient;

        assert_eq!(FormLimits::new().max_field_size, 1024 * 1024);
        assert_eq!(FormLimits::new().max_fields_size, 2 * 1024 * 1024);

        // 1. Single text field exceeding `max_field_size` returns `PayloadTooLarge` even when the
        //    route's overall `max_size` permits much larger uploads.
        let single_exceed_body = format!(
            "--b\r\nContent-Disposition: form-data; name=\"bio\"\r\n\r\n{}\r\n--b--\r\n",
            "a".repeat(129)
        );
        let mut req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(single_exceed_body.clone())
            .build();
        req.set_form_limits(FormLimits::new().max_field_size(128).max_fields_size(1024));
        assert!(matches!(
            req.form_data_max_size(10 * 1024 * 1024).await,
            Err(ParseError::PayloadTooLarge)
        ));

        // Exact `max_field_size` succeeds, and `usize::MAX` removes the bound.
        let single_exact_body = format!(
            "--b\r\nContent-Disposition: form-data; name=\"bio\"\r\n\r\n{}\r\n--b--\r\n",
            "a".repeat(128)
        );
        let mut exact_req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(single_exact_body)
            .build();
        exact_req.set_form_limits(FormLimits::new().max_field_size(128).max_fields_size(1024));
        assert_eq!(
            exact_req
                .form_data_max_size(10 * 1024 * 1024)
                .await
                .unwrap()
                .fields
                .get("bio")
                .map(String::len),
            Some(128)
        );

        let mut unlimited_req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(single_exceed_body)
            .build();
        unlimited_req.set_form_limits(
            FormLimits::new()
                .max_field_size(usize::MAX)
                .max_fields_size(usize::MAX),
        );
        assert_eq!(
            unlimited_req
                .form_data_max_size(10 * 1024 * 1024)
                .await
                .unwrap()
                .fields
                .get("bio")
                .map(String::len),
            Some(129)
        );

        // 2. Cumulative text fields exceeding `max_fields_size` return `PayloadTooLarge`.
        let cumulative_body = format!(
            concat!(
                "--b\r\nContent-Disposition: form-data; name=\"f1\"\r\n\r\n{}\r\n",
                "--b\r\nContent-Disposition: form-data; name=\"f2\"\r\n\r\n{}\r\n",
                "--b\r\nContent-Disposition: form-data; name=\"f3\"\r\n\r\n{}\r\n",
                "--b--\r\n",
            ),
            "x".repeat(100),
            "y".repeat(100),
            "z".repeat(57),
        );
        let mut cum_req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(cumulative_body)
            .build();
        cum_req.set_form_limits(FormLimits::new().max_field_size(128).max_fields_size(256));
        assert!(matches!(
            cum_req.form_data_max_size(10 * 1024 * 1024).await,
            Err(ParseError::PayloadTooLarge)
        ));

        // 3. Invalid UTF-8 `0xFF` bytes (each expanding 3x to 3-byte U+FFFD) cannot exceed either
        //    `max_field_size` or `max_fields_size` after lossy UTF-8 decoding.
        let mut single_utf8_expansion =
            b"--b\r\nContent-Disposition: form-data; name=\"raw\"\r\n\r\n".to_vec();
        // 50 raw `0xFF` bytes <= 100 wire limit, but 150 decoded UTF-8 bytes > 100 limit.
        single_utf8_expansion.extend(std::iter::repeat_n(0xFFu8, 50));
        single_utf8_expansion.extend_from_slice(b"\r\n--b--\r\n");

        let mut utf8_field_req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(single_utf8_expansion)
            .build();
        utf8_field_req.set_form_limits(FormLimits::new().max_field_size(100).max_fields_size(500));
        assert!(matches!(
            utf8_field_req.form_data_max_size(10 * 1024 * 1024).await,
            Err(ParseError::PayloadTooLarge)
        ));

        let mut cumulative_utf8_expansion = Vec::new();
        for idx in 0..3 {
            cumulative_utf8_expansion.extend_from_slice(
                format!("--b\r\nContent-Disposition: form-data; name=\"u{idx}\"\r\n\r\n")
                    .as_bytes(),
            );
            // Each field: 30 raw bytes -> 90 decoded bytes (<= 100 per-field cap),
            // 3 fields combined: 90 raw bytes (<= 200), but 270 decoded bytes (> 200 cap).
            cumulative_utf8_expansion.extend(std::iter::repeat_n(0xFFu8, 30));
            cumulative_utf8_expansion.extend_from_slice(b"\r\n");
        }
        cumulative_utf8_expansion.extend_from_slice(b"--b--\r\n");

        let mut utf8_total_req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(cumulative_utf8_expansion)
            .build();
        utf8_total_req.set_form_limits(FormLimits::new().max_field_size(100).max_fields_size(200));
        assert!(matches!(
            utf8_total_req.form_data_max_size(10 * 1024 * 1024).await,
            Err(ParseError::PayloadTooLarge)
        ));

        // 4. Large disk-streamed file upload (> `max_fields_size` = 2 MiB) succeeds with default
        //    `FormLimits` alongside ordinary text fields.
        let file_chunk = Bytes::from(vec![b'F'; 1024 * 1024]);
        let frames = [
            Bytes::from_static(
                b"--b\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nquarterly-report\r\n",
            ),
            Bytes::from_static(
                b"--b\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"report.bin\"\r\n\r\n",
            ),
        ]
        .into_iter()
        .chain(std::iter::repeat_n(file_chunk, 3))
        .chain([
            Bytes::from_static(
                b"\r\n--b\r\nContent-Disposition: form-data; name=\"tag\"\r\n\r\nfinance\r\n--b--\r\n",
            ),
        ])
        .map(|bytes| Ok::<_, crate::BoxedError>(Frame::data(bytes)));

        let body = ReqBody::Boxed {
            inner: Box::pin(StreamBody::new(futures_util::stream::iter(frames))),
            fuse_config: None,
        };
        let mut large_file_req = TestClient::post("http://localhost/")
            .add_header("content-type", "multipart/form-data; boundary=b", true)
            .body(body)
            .build();
        let form = large_file_req
            .form_data_max_size(5 * 1024 * 1024)
            .await
            .expect(
                "default FormLimits must allow disk-streamed files larger than max_fields_size",
            );
        assert_eq!(
            form.fields.get("title").map(String::as_str),
            Some("quarterly-report")
        );
        assert_eq!(form.fields.get("tag").map(String::as_str), Some("finance"));
        assert_eq!(
            form.files.get("upload").map(FilePart::size),
            Some(3 * 1024 * 1024)
        );
    }
}
