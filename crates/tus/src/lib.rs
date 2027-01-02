#![cfg_attr(test, allow(clippy::unwrap_used))]
//! TUS (Resumable Upload Protocol) implementation for the Salvo web framework.
//!
//! [TUS](https://tus.io/) is an open protocol for resumable file uploads over HTTP.
//! It allows reliable uploads of large files by enabling pause and resume functionality,
//! making it ideal for unreliable network conditions.
//!
//! # Features
//!
//! - Resumable uploads - Clients can resume interrupted uploads
//! - Upload metadata - Attach custom metadata to uploads
//! - Configurable max size - Limit upload file sizes
//! - Lifecycle hooks - React to upload events
//! - Customizable storage - Implement your own storage backend
//!
//! # Example
//!
//! ```ignore
//! use salvo_tus::{Tus, MaxSize};
//! use salvo_core::prelude::*;
//!
//! let tus = Tus::new()
//!     .path("/uploads")
//!     .max_size(MaxSize::Fixed(100 * 1024 * 1024));  // 100 MB limit
//!
//! let router = Router::new()
//!     .push(tus.into_router());
//!
//! let acceptor = TcpListener::new("0.0.0.0:8080").bind().await;
//! Server::new(acceptor).serve(router).await;
//! ```
//!
//! # TUS Protocol Endpoints
//!
//! The router created by `into_router()` handles:
//!
//! | Method | Path | Description |
//! |--------|------|-------------|
//! | OPTIONS | `/uploads` | Returns TUS protocol capabilities |
//! | POST | `/uploads` | Creates a new upload |
//! | HEAD | `/uploads/{id}` | Returns upload progress |
//! | PATCH | `/uploads/{id}` | Uploads a chunk |
//! | DELETE | `/uploads/{id}` | Cancels an upload |
//! | GET | `/uploads/{id}` | Downloads the uploaded file |
//!
//! Downloads can read incomplete uploads, but expose only the committed offset
//! reported by HEAD. Length, ranges and validators describe that same prefix.
//! A streaming download holds a shared upload lock until its body reaches EOF,
//! is dropped, or exceeds [`Tus::with_download_idle_timeout`] (60 seconds by
//! default); PATCH and DELETE wait for it, preventing a changing file from
//! invalidating the response. Deployments sharing a store across processes
//! must supply a locker shared by those processes.
//!
//! # Lifecycle Hooks
//!
//! React to upload events:
//!
//! ```ignore
//! let tus = Tus::new()
//!     .on_upload_create(|req, upload_info| async move {
//!         println!("New upload: {:?}", upload_info);
//!         Ok(UploadPatch::default())
//!     })
//!     .on_upload_finish(|req, upload_info| async move {
//!         println!("Upload complete: {:?}", upload_info);
//!         Ok(UploadFinishPatch::default())
//!     });
//! ```
//!
//! # Custom Upload ID
//!
//! Generate custom upload IDs:
//!
//! ```ignore
//! let tus = Tus::new()
//!     .upload_id_naming_function(|req, metadata| async move {
//!         Ok(uuid::Uuid::new_v4().to_string())
//!     });
//! ```
//!
//! # Storage Backends
//!
//! By default, files are stored on disk using `DiskStore`.
//! Implement `DataStore` trait for custom storage (S3, database, etc.).
//!
//! Read more: <https://salvo.rs>

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;

use crate::options::{MaxSize, TusOptions, UploadFinishPatch, UploadPatch};
use crate::utils::normalize_path;

mod handlers;
mod method_override;

/// Pure-Rust TUS `checksum` extension algorithms and `Upload-Checksum` parsing.
pub mod checksum;
/// Error types returned by the tus implementation.
pub mod error;
/// Lock abstractions used to serialize upload access.
pub mod lockers;
/// Configuration types and hooks for [`Tus`].
pub mod options;
/// Storage abstractions and built-in storage backends.
pub mod stores;
/// Utility helpers for tus headers, paths, and upload IDs.
pub mod utils;

pub use checksum::{ChecksumAlgorithm, SUPPORTED_CHECKSUM_ALGORITHMS, UploadChecksum};
pub use error::{ProtocolError, TusError, TusResult};
pub use handlers::{GenerateUrlCtx, Metadata};
pub use lockers::memory_locker::MemoryLocker;
pub use lockers::{LockGuard, Locker};
use salvo_core::{Depot, Request, Router, handler};
pub use stores::{ByteStream, DataStore, DiskStore, Extension, StoreInfo, UploadInfo};

/// Supported tus protocol version.
pub const TUS_VERSION: &str = "1.0.0";
/// `Tus-Resumable` header name.
pub const H_TUS_RESUMABLE: &str = "tus-resumable";
/// `Tus-Version` header name.
pub const H_TUS_VERSION: &str = "tus-version";
/// `Tus-Extension` header name.
pub const H_TUS_EXTENSION: &str = "tus-extension";
/// `Tus-Max-Size` header name.
pub const H_TUS_MAX_SIZE: &str = "tus-max-size";
/// `Tus-Checksum-Algorithm` header name.
pub const H_TUS_CHECKSUM_ALGORITHM: &str = "tus-checksum-algorithm";

/// `Access-Control-Allow-Methods` header name.
pub const H_ACCESS_CONTROL_ALLOW_METHODS: &str = "access-control-allow-methods";
/// `Access-Control-Allow-Headers` header name.
pub const H_ACCESS_CONTROL_ALLOW_HEADERS: &str = "access-control-allow-headers";
/// `Access-Control-Request-Headers` header name.
pub const H_ACCESS_CONTROL_REQUEST_HEADERS: &str = "access-control-request-headers";
/// `Access-Control-Max-Age` header name.
pub const H_ACCESS_CONTROL_MAX_AGE: &str = "access-control-max-age";

/// `Upload-Length` header name.
pub const H_UPLOAD_LENGTH: &str = "upload-length";
/// `Upload-Offset` header name.
pub const H_UPLOAD_OFFSET: &str = "upload-offset";
/// `Upload-Metadata` header name.
pub const H_UPLOAD_METADATA: &str = "upload-metadata";
/// `Upload-Concat` header name.
pub const H_UPLOAD_CONCAT: &str = "upload-concat";
/// `Upload-Defer-Length` header name.
pub const H_UPLOAD_DEFER_LENGTH: &str = "upload-defer-length";
/// `Upload-Expires` header name.
pub const H_UPLOAD_EXPIRES: &str = "upload-expires";
/// `Upload-Checksum` header name.
pub const H_UPLOAD_CHECKSUM: &str = "upload-checksum";

/// `Content-Type` header name.
pub const H_CONTENT_TYPE: &str = "content-type";
/// `Content-Length` header name.
pub const H_CONTENT_LENGTH: &str = "content-length";
/// Content type for tus `PATCH` request bodies.
pub const CT_OFFSET_OCTET_STREAM: &str = "application/offset+octet-stream";

/// Reason a tus request was interrupted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancellationReason {
    /// The request was aborted by the client or transport.
    Abort,
    /// The request was cancelled by local control flow.
    Cancel,
}

/// Receiver side of a cancellation notification.
#[derive(Clone, Debug)]
pub struct CancellationSignal {
    receiver: watch::Receiver<Option<CancellationReason>>,
}

impl CancellationSignal {
    /// Returns the current cancellation reason, if cancellation has happened.
    #[must_use]
    pub fn reason(&self) -> Option<CancellationReason> {
        *self.receiver.borrow()
    }

    /// Returns `true` when this signal has been cancelled or aborted.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.reason().is_some()
    }

    /// Returns `true` when the signal was cancelled because the request aborted.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        matches!(self.reason(), Some(CancellationReason::Abort))
    }

    /// Waits until cancellation is observed and returns its reason.
    pub async fn cancelled(&mut self) -> CancellationReason {
        loop {
            if let Some(reason) = *self.receiver.borrow() {
                return reason;
            }
            if self.receiver.changed().await.is_err() {
                return CancellationReason::Cancel;
            }
        }
    }
}

/// Shared cancellation state for a tus request.
#[derive(Clone, Debug)]
pub struct CancellationContext {
    /// Signal observed by async operations that should stop when the request is cancelled.
    pub signal: CancellationSignal,
    sender: watch::Sender<Option<CancellationReason>>,
}

impl CancellationContext {
    /// Creates a new cancellation context.
    #[must_use]
    pub fn new() -> Self {
        let (sender, receiver) = watch::channel(None);
        Self {
            signal: CancellationSignal { receiver },
            sender,
        }
    }

    /// Marks the request as aborted.
    pub fn abort(&self) {
        let _ = self.sender.send(Some(CancellationReason::Abort));
    }

    /// Marks the request as cancelled.
    pub fn cancel(&self) {
        let _ = self.sender.send(Some(CancellationReason::Cancel));
    }
}

impl Default for CancellationContext {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
struct TusStateHoop {
    state: Arc<Tus>,
}

#[handler]
impl TusStateHoop {
    async fn handle(&self, depot: &mut Depot) {
        depot.insert_typed(self.state.clone());
    }
}

/// Builder and router factory for tus resumable upload endpoints.
#[derive(Clone)]
pub struct Tus {
    options: TusOptions,
    store: Arc<dyn DataStore>,
}
impl std::fmt::Debug for Tus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tus")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}
impl Default for Tus {
    fn default() -> Self {
        Self::new()
    }
}

// Tus service Configuration
impl Tus {
    /// Creates a tus service with default options and a [`DiskStore`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            options: TusOptions::default(),
            store: Arc::new(DiskStore::new()),
        }
    }

    /// Creates a service from the complete public configuration.
    #[must_use]
    pub fn with_options(mut options: TusOptions) -> Self {
        options.path = normalize_path(&options.path);
        Self {
            options,
            store: Arc::new(DiskStore::new()),
        }
    }

    /// Returns the configuration used by this service.
    #[must_use]
    pub fn options(&self) -> &TusOptions {
        &self.options
    }

    /// Changes configuration before mounting the router.
    pub fn options_mut(&mut self) -> &mut TusOptions {
        &mut self.options
    }

    /// Sets the route path where tus endpoints are mounted.
    #[must_use]
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.options.path = normalize_path(&path.into());
        self
    }

    /// Sets the maximum upload size policy.
    #[must_use]
    pub fn max_size(mut self, max_size: MaxSize) -> Self {
        self.options.max_size = Some(max_size);
        self
    }

    /// Controls whether generated `Location` headers use relative URLs.
    ///
    /// If you set this to `false` without also setting a trusted origin, absolute
    /// URLs are derived from inbound request headers. Prefer
    /// [`Self::absolute_location`] for production absolute URLs.
    #[must_use]
    pub fn relative_location(mut self, yes: bool) -> Self {
        self.options.relative_location = yes;
        self
    }

    /// Sets the trusted origin used for absolute `Location` headers.
    ///
    /// This only sets the origin. Use [`Self::absolute_location`] when you want
    /// to both enable absolute URLs and pin them to a trusted origin.
    #[must_use]
    pub fn canonical_origin(mut self, origin: impl Into<String>) -> Self {
        self.options.canonical_origin = Some(origin.into());
        self
    }

    /// Uses absolute `Location` headers with a fixed, trusted origin.
    ///
    /// This is a convenience for calling [`Self::relative_location`] with
    /// `false` and then [`Self::canonical_origin`]. It avoids deriving absolute
    /// upload URLs from client-controlled `Host` or forwarded headers.
    #[must_use]
    pub fn absolute_location(mut self, origin: impl Into<String>) -> Self {
        self.options.relative_location = false;
        self.options.canonical_origin = Some(origin.into());
        self
    }

    /// Enables consulting `Forwarded` and `X-Forwarded-*` headers when generating absolute
    /// `Location` URLs without a `canonical_origin`, selecting the `hops`-th comma-separated
    /// entry from the right so client-prepended spoofed entries on the left are ignored.
    ///
    /// If an inbound forwarded header contains fewer than `hops` entries, forwarded overrides
    /// fail closed to the direct request authority and transport scheme. Passing `0` disables
    /// forwarded-header overrides.
    #[must_use]
    pub fn respect_forwarded_headers_with_hops(mut self, hops: usize) -> Self {
        self.options.trusted_proxy_hops = (hops > 0).then_some(hops);
        self
    }

    /// Sets the allowed CORS origins for tus responses.
    #[must_use]
    pub fn allowed_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options.allowed_origins = origins.into_iter().map(Into::into).collect();
        self
    }

    /// Adds extra request headers accepted by CORS preflight responses.
    #[must_use]
    pub fn allowed_headers<I, S>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options.allowed_headers = headers.into_iter().map(Into::into).collect();
        self
    }

    /// Adds extra response headers exposed to browsers by CORS.
    #[must_use]
    pub fn exposed_headers<I, S>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options.exposed_headers = headers.into_iter().map(Into::into).collect();
        self
    }

    /// Controls whether CORS responses allow credentials.
    #[must_use]
    pub fn allow_credentials(mut self, yes: bool) -> Self {
        self.options.allowed_credentials = yes;
        self
    }

    /// Controls whether the `GET /{id}` download endpoint is enabled.
    ///
    /// Enabled (`true`) by default. When set to `false`, `GET` requests for
    /// uploads are disabled (`405 Method Not Allowed`) and `GET` is omitted
    /// from `Access-Control-Allow-Methods` on `OPTIONS` responses.
    #[must_use]
    pub fn enable_download(mut self, yes: bool) -> Self {
        self.options.enable_download = yes;
        self
    }

    /// Sets the maximum idle duration allowed between body polls on a streaming
    /// `GET /{id}` download before closing the open file/reader stream and
    /// releasing its shared upload read lock.
    ///
    /// Defaults to 60 seconds. Passing [`std::time::Duration::ZERO`] disables
    /// the idle watchdog.
    #[must_use]
    pub fn with_download_idle_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.options = self.options.with_download_idle_timeout(timeout);
        self
    }

    /// Disables the idle timeout watchdog on streaming `GET /{id}` downloads.
    #[must_use]
    pub fn without_download_idle_timeout(mut self) -> Self {
        self.options = self.options.without_download_idle_timeout();
        self
    }

    /// Sets the [`DataStore`] used to persist uploads.
    #[must_use]
    pub fn store(mut self, store: impl DataStore) -> Self {
        self.store = Arc::new(store);
        self
    }

    /// Sets the local disk root directory used by the [`DiskStore`].
    ///
    /// If the current store is already a [`DiskStore`], its configured
    /// [`DiskStore::max_uploads`] and [`DiskStore::expiration`] policies are
    /// preserved under the new `root`. Otherwise, this replaces the custom store
    /// with a [`DiskStore`] rooted at `root`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use salvo_tus::Tus;
    ///
    /// let tus = Tus::new().storage_root("/var/uploads/tus");
    /// ```
    #[must_use]
    pub fn storage_root(self, root: impl Into<PathBuf>) -> Self {
        let updated = match (self.store.as_ref() as &dyn std::any::Any).downcast_ref::<DiskStore>()
        {
            Some(existing) => existing.clone().disk_root(root),
            None => DiskStore::new().disk_root(root),
        };
        self.store(updated)
    }

    /// Sets the maximum number of active uploads when using [`DiskStore`].
    ///
    /// If a custom non-[`DiskStore`] backend is configured, it is left unchanged
    /// and a warning is logged.
    #[must_use]
    pub fn max_uploads(self, max_uploads: usize) -> Self {
        if let Some(existing) =
            (self.store.as_ref() as &dyn std::any::Any).downcast_ref::<DiskStore>()
        {
            let updated = existing.clone().max_uploads(max_uploads);
            self.store(updated)
        } else {
            tracing::warn!(
                "Tus::max_uploads applies only to DiskStore; configure custom DataStore limits directly"
            );
            self
        }
    }

    /// Sets the unfinished-upload expiration window when using [`DiskStore`].
    ///
    /// If a custom non-[`DiskStore`] backend is configured, it is left unchanged
    /// and a warning is logged.
    #[must_use]
    pub fn upload_expiration(self, expiration: std::time::Duration) -> Self {
        if let Some(existing) =
            (self.store.as_ref() as &dyn std::any::Any).downcast_ref::<DiskStore>()
        {
            let updated = existing.clone().expiration(expiration);
            self.store(updated)
        } else {
            tracing::warn!(
                "Tus::upload_expiration applies only to DiskStore; configure custom DataStore expiration directly"
            );
            self
        }
    }

    /// Sets the [`Locker`] used to serialize concurrent writes to the same upload.
    #[must_use]
    pub fn locker(mut self, locker: impl Locker) -> Self {
        self.options.locker = Arc::new(locker);
        self
    }

    /// Deletes expired unfinished uploads from the configured [`DataStore`],
    /// coordinating per-upload locks through this service's [`Locker`], and
    /// returns the number of removed uploads.
    pub async fn delete_expired(&self) -> TusResult<u32> {
        self.store
            .delete_expired(self.options.locker.as_ref())
            .await
    }

    /// Spawns a background task that periodically purges expired unfinished
    /// uploads from the configured [`DataStore`], coordinating per-upload locks
    /// through this service's [`Locker`].
    ///
    /// Call [`JoinHandle::abort`](tokio::task::JoinHandle::abort) on the
    /// returned handle to cancel the periodic task during shutdown. Passing
    /// [`std::time::Duration::ZERO`] clamps the sweep interval to `100ms`.
    #[must_use]
    pub fn spawn_cleanup_task(&self, interval: std::time::Duration) -> tokio::task::JoinHandle<()> {
        let store = Arc::clone(&self.store);
        let locker = Arc::clone(&self.options.locker);
        let period = if interval.is_zero() {
            std::time::Duration::from_millis(100)
        } else {
            interval
        };
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if let Err(err) = store.delete_expired(locker.as_ref()).await {
                    tracing::warn!(error = %err, "periodic tus expired-upload cleanup failed");
                }
            }
        })
    }

    /// Builds the Salvo router that serves the configured tus endpoints.
    ///
    /// Only POST requests may carry `X-HTTP-Method-Override`. Other methods
    /// with that header are rejected. Overrides are resolved at endpoint selection,
    /// before any service or router hoops run. Those hoops and lifecycle hooks
    /// see the effective method. Filters outside this router still see the
    /// original wire method; use hoops for access control by effective method.
    pub fn into_router(mut self) -> Router {
        self.options.path = normalize_path(&self.options.path);
        let base_path = self.options.path.clone();
        if !self.options.relative_location && self.options.canonical_origin.is_none() {
            tracing::warn!(
                "Tus is configured with relative_location(false) but no canonical_origin; \
                 absolute Location headers will be derived from the inbound Host / Forwarded \
                 headers, which a misbehaving client or unauthenticated proxy can spoof. \
                 Set Tus::absolute_location(\"https://your.host\") to pin the origin."
            );
        }
        let enable_download = self.options.enable_download;
        let state = Arc::new(self);

        let mut router = Router::with_path(base_path)
            .hoop(TusStateHoop { state })
            .push(handlers::options_handler())
            .push(handlers::post_handler())
            .push(handlers::head_handler())
            .push(handlers::patch_handler())
            .push(handlers::delete_handler());
        if enable_download {
            router = router.push(handlers::get_handler());
        }
        router.push(method_override::invalid_override_router())
    }
}

// Hooks
impl Tus {
    /// Sets the function used to derive the upload ID from an incoming `POST`.
    #[must_use]
    pub fn upload_id_naming_function<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(&Request, Option<Metadata>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, TusError>> + Send + 'static,
    {
        self.options.upload_id_naming_function = Arc::new(move |req, meta| Box::pin(f(req, meta)));
        self
    }

    /// Sets the function that generates the upload location URL returned in the
    /// `Location` header.
    #[must_use]
    pub fn generate_url_function<F>(mut self, f: F) -> Self
    where
        F: Fn(&Request, GenerateUrlCtx) -> Result<String, TusError> + Send + Sync + 'static,
    {
        self.options.generate_url_function = Some(Arc::new(f));
        self
    }
}

// Lifecycle
impl Tus {
    /// Sets an async hook that runs at the start of every tus request.
    #[must_use]
    pub fn on_incoming_request<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(&Request, String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.options.on_incoming_request = Some(Arc::new(move |req, id| Box::pin(f(req, id))));
        self
    }

    /// Sets a synchronous hook that runs at the start of every tus request.
    #[must_use]
    pub fn on_incoming_request_sync<F>(mut self, f: F) -> Self
    where
        F: Fn(&Request, String) + Send + Sync + 'static,
    {
        self.options.on_incoming_request = Some(Arc::new(move |req, id| {
            f(req, id);
            Box::pin(async move {})
        }));
        self
    }

    /// Sets the hook invoked when a new upload is being created.
    #[must_use]
    pub fn on_upload_create<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(&Request, UploadInfo) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<UploadPatch, TusError>> + Send + 'static,
    {
        self.options.on_upload_create = Some(Arc::new(move |req, upload| Box::pin(f(req, upload))));
        self
    }

    /// Sets the hook invoked when an upload completes.
    ///
    /// The hook runs for creation requests that complete an upload and for a
    /// PATCH that transitions an unfinished upload to completion. An empty
    /// PATCH on an already completed upload does not repeat the hook. A hook
    /// error does not undo stored bytes. Failure, request cancellation or process
    /// termination after the upload commits does not guarantee another hook
    /// invocation, even if the client retries PATCH. This hook is not a durable
    /// delivery queue. Applications requiring reliable completion processing
    /// should persist an idempotent task or outbox record and reconcile completed
    /// uploads to recover notifications lost before that record was persisted.
    #[must_use]
    pub fn on_upload_finish<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(&Request, UploadInfo) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<UploadFinishPatch, TusError>> + Send + 'static,
    {
        self.options.on_upload_finish = Some(Arc::new(move |req, upload| Box::pin(f(req, upload))));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constants() {
        assert_eq!(TUS_VERSION, "1.0.0");
        assert_eq!(H_TUS_RESUMABLE, "tus-resumable");
        assert_eq!(H_TUS_VERSION, "tus-version");
        assert_eq!(H_TUS_EXTENSION, "tus-extension");
        assert_eq!(H_TUS_MAX_SIZE, "tus-max-size");
        assert_eq!(H_UPLOAD_LENGTH, "upload-length");
        assert_eq!(H_UPLOAD_OFFSET, "upload-offset");
        assert_eq!(H_UPLOAD_METADATA, "upload-metadata");
        assert_eq!(H_UPLOAD_CONCAT, "upload-concat");
        assert_eq!(H_UPLOAD_DEFER_LENGTH, "upload-defer-length");
        assert_eq!(H_UPLOAD_EXPIRES, "upload-expires");
        assert_eq!(H_CONTENT_TYPE, "content-type");
        assert_eq!(H_CONTENT_LENGTH, "content-length");
        assert_eq!(CT_OFFSET_OCTET_STREAM, "application/offset+octet-stream");
    }

    #[test]
    fn test_cancellation_reason_equality() {
        assert_eq!(CancellationReason::Abort, CancellationReason::Abort);
        assert_eq!(CancellationReason::Cancel, CancellationReason::Cancel);
        assert_ne!(CancellationReason::Abort, CancellationReason::Cancel);
    }

    #[test]
    #[tracing_test::traced_test]
    fn test_into_router_warns_on_absolute_location_without_canonical_origin() {
        let _ = Tus::new().relative_location(false).into_router();
        assert!(logs_contain(
            "no canonical_origin; absolute Location headers will be derived from"
        ));
    }

    #[test]
    #[tracing_test::traced_test]
    fn test_into_router_does_not_warn_when_relative_location_is_true() {
        let _ = Tus::new().relative_location(true).into_router();
        assert!(!logs_contain("canonical_origin"));
    }

    #[test]
    #[tracing_test::traced_test]
    fn test_into_router_does_not_warn_when_canonical_origin_is_set() {
        let _ = Tus::new()
            .relative_location(false)
            .canonical_origin("https://uploads.example.com")
            .into_router();
        assert!(!logs_contain("no canonical_origin"));
    }

    #[test]
    #[tracing_test::traced_test]
    fn test_into_router_does_not_warn_when_absolute_location_is_set() {
        let _ = Tus::new()
            .absolute_location("https://uploads.example.com")
            .into_router();
        assert!(!logs_contain("no canonical_origin"));
    }

    #[test]
    fn test_cancellation_reason_clone_copy() {
        let reason = CancellationReason::Abort;
        let cloned = reason;
        let copied = reason;
        assert_eq!(reason, cloned);
        assert_eq!(reason, copied);
    }

    #[test]
    fn test_cancellation_reason_debug() {
        let debug = format!("{:?}", CancellationReason::Abort);
        assert_eq!(debug, "Abort");

        let debug = format!("{:?}", CancellationReason::Cancel);
        assert_eq!(debug, "Cancel");
    }

    #[test]
    fn test_cancellation_context_new() {
        let ctx = CancellationContext::new();
        assert!(!ctx.signal.is_cancelled());
        assert!(!ctx.signal.is_aborted());
        assert!(ctx.signal.reason().is_none());
    }

    #[test]
    fn test_cancellation_context_default() {
        let ctx = CancellationContext::default();
        assert!(!ctx.signal.is_cancelled());
    }

    #[test]
    fn test_cancellation_context_abort() {
        let ctx = CancellationContext::new();
        ctx.abort();

        assert!(ctx.signal.is_cancelled());
        assert!(ctx.signal.is_aborted());
        assert_eq!(ctx.signal.reason(), Some(CancellationReason::Abort));
    }

    #[test]
    fn test_cancellation_context_cancel() {
        let ctx = CancellationContext::new();
        ctx.cancel();

        assert!(ctx.signal.is_cancelled());
        assert!(!ctx.signal.is_aborted());
        assert_eq!(ctx.signal.reason(), Some(CancellationReason::Cancel));
    }

    #[test]
    fn test_cancellation_signal_clone() {
        let ctx = CancellationContext::new();
        let signal1 = ctx.signal.clone();
        let signal2 = ctx.signal.clone();

        assert!(!signal1.is_cancelled());
        assert!(!signal2.is_cancelled());

        ctx.abort();

        assert!(signal1.is_cancelled());
        assert!(signal2.is_cancelled());
    }

    #[test]
    fn test_cancellation_context_clone() {
        let ctx1 = CancellationContext::new();
        let ctx2 = ctx1.clone();

        // Both contexts share the same sender/receiver
        ctx1.abort();

        assert!(ctx2.signal.is_cancelled());
    }

    #[tokio::test]
    async fn test_cancellation_signal_cancelled_async() {
        let ctx = CancellationContext::new();
        let mut signal = ctx.signal.clone();

        // Spawn a task to cancel after a short delay
        let ctx_clone = ctx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            ctx_clone.cancel();
        });

        let reason = signal.cancelled().await;
        assert_eq!(reason, CancellationReason::Cancel);
    }

    #[tokio::test]
    async fn test_cancellation_signal_cancelled_already_cancelled() {
        let ctx = CancellationContext::new();
        ctx.abort();

        let mut signal = ctx.signal.clone();
        let reason = signal.cancelled().await;
        assert_eq!(reason, CancellationReason::Abort);
    }

    #[test]
    fn test_cancellation_context_debug() {
        let ctx = CancellationContext::new();
        let debug = format!("{ctx:?}");
        assert!(debug.contains("CancellationContext"));
    }

    #[test]
    fn test_cancellation_signal_debug() {
        let ctx = CancellationContext::new();
        let debug = format!("{:?}", ctx.signal);
        assert!(debug.contains("CancellationSignal"));
    }

    #[test]
    fn test_tus_new() {
        let tus = Tus::new();
        assert_eq!(tus.options.path, "/tus-files");
    }

    #[test]
    fn test_tus_default() {
        let tus = Tus::default();
        assert_eq!(tus.options.path, "/tus-files");
    }

    #[test]
    fn test_tus_path() {
        let tus = Tus::new().path("/custom/uploads");
        assert_eq!(tus.options.path, "/custom/uploads");
    }

    #[test]
    fn test_tus_max_size() {
        let tus = Tus::new().max_size(MaxSize::Fixed(1024 * 1024));
        match &tus.options.max_size {
            Some(MaxSize::Fixed(size)) => assert_eq!(*size, 1024 * 1024),
            _ => panic!("Expected Fixed max_size"),
        }
    }

    #[test]
    fn test_tus_relative_location() {
        let tus = Tus::new().relative_location(false);
        assert!(!tus.options.relative_location);

        let tus = Tus::new().relative_location(true);
        assert!(tus.options.relative_location);
    }

    #[test]
    fn test_tus_absolute_location() {
        let tus = Tus::new().absolute_location("https://uploads.example.com");
        assert!(!tus.options.relative_location);
        assert_eq!(
            tus.options.canonical_origin.as_deref(),
            Some("https://uploads.example.com")
        );
    }

    #[test]
    fn test_tus_cors_options() {
        let tus = Tus::new()
            .allowed_origins(["https://app.example.com"])
            .allowed_headers(["X-Upload-Token"])
            .exposed_headers(["X-Upload-Id"])
            .allow_credentials(true);

        assert_eq!(
            tus.options.allowed_origins,
            vec!["https://app.example.com".to_owned()]
        );
        assert_eq!(
            tus.options.allowed_headers,
            vec!["X-Upload-Token".to_owned()]
        );
        assert_eq!(tus.options.exposed_headers, vec!["X-Upload-Id".to_owned()]);
        assert!(tus.options.allowed_credentials);
    }

    #[test]
    fn test_tus_locker() {
        use lockers::memory_locker::MemoryLocker;

        let tus = Tus::new().locker(MemoryLocker::new());
        // Just verify it compiles and doesn't panic
        assert!(Arc::strong_count(&tus.options.locker) >= 1);
    }

    #[test]
    fn test_tus_store() {
        let tus = Tus::new().store(stores::DiskStore::new());
        // Just verify it compiles and doesn't panic
        assert!(Arc::strong_count(&tus.store) >= 1);
    }

    #[tokio::test]
    async fn test_tus_storage_root_uses_custom_directory() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let tus = Tus::new().storage_root(temp_dir.path());

        let info = UploadInfo {
            id: "storage-root-test".to_owned(),
            size: Some(0),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01T00:00:00Z".to_owned(),
        };

        let created = tus.store.create(info).await.unwrap();
        let stored_path = created.storage.unwrap().path;
        assert!(
            stored_path.starts_with(&*temp_dir.path().to_string_lossy()),
            "expected upload to live under custom root, got {stored_path}"
        );
    }

    #[tokio::test]
    async fn test_tus_storage_root_preserves_disk_store_limits_and_expiration() {
        let initial_dir = tempfile::TempDir::new().unwrap();
        let relocated_dir = tempfile::TempDir::new().unwrap();
        let store =
            DiskStore::with_limits(initial_dir.path(), 1, std::time::Duration::from_secs(600));
        let tus = Tus::new().store(store).storage_root(relocated_dir.path());

        assert_eq!(
            tus.store.get_expiration(),
            Some(std::time::Duration::from_secs(600))
        );
        tus.store
            .create(UploadInfo {
                id: "first-slot".to_owned(),
                size: Some(0),
                offset: Some(0),
                metadata: None,
                storage: None,
                creation_date: "2024-01-01T00:00:00Z".to_owned(),
            })
            .await
            .unwrap();
        assert!(matches!(
            tus.store
                .create(UploadInfo {
                    id: "second-slot".to_owned(),
                    size: Some(0),
                    offset: Some(0),
                    metadata: None,
                    storage: None,
                    creation_date: "2024-01-01T00:00:00Z".to_owned(),
                })
                .await,
            Err(TusError::PayloadTooLarge)
        ));
    }

    #[test]
    fn test_tus_into_router() {
        let tus = Tus::new().path("/uploads");
        let _router = tus.into_router();
        // Router creation should succeed
    }

    #[test]
    fn test_tus_clone() {
        let tus = Tus::new().path("/test");
        let cloned = tus;
        assert_eq!(cloned.options.path, "/test");
    }

    #[test]
    fn test_tus_builder_chain() {
        let tus = Tus::new()
            .path("/api/tus")
            .max_size(MaxSize::Fixed(10 * 1024 * 1024))
            .relative_location(false);

        assert_eq!(tus.options.path, "/api/tus");
        assert!(!tus.options.relative_location);
        match &tus.options.max_size {
            Some(MaxSize::Fixed(size)) => assert_eq!(*size, 10 * 1024 * 1024),
            _ => panic!("Expected Fixed max_size"),
        }
    }

    #[tokio::test]
    async fn test_tus_upload_id_naming_function() {
        let tus = Tus::new()
            .upload_id_naming_function(|_req, _meta| async move { Ok("custom-id".to_owned()) });

        // Verify the function is set by calling it
        let req = Request::default();
        let result = (tus.options.upload_id_naming_function)(&req, None).await;
        assert_eq!(result.unwrap(), "custom-id");
    }

    #[tokio::test]
    async fn test_tus_rejects_unsafe_generated_upload_id_as_bad_request() {
        use salvo_core::Service;
        use salvo_core::http::StatusCode;
        use salvo_core::test::TestClient;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let tus = Tus::new()
            .store(stores::DiskStore::new().disk_root(temp_dir.path()))
            .upload_id_naming_function(|_req, _meta| async move { Ok("file.txt".to_owned()) });
        let service = Service::new(tus.into_router());

        let response = TestClient::post("http://localhost/tus-files")
            .add_header(H_TUS_RESUMABLE, TUS_VERSION, true)
            .add_header(H_UPLOAD_LENGTH, "0", true)
            .send(&service)
            .await;

        assert_eq!(response.status_code.unwrap(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_tus_generate_url_function() {
        let tus = Tus::new()
            .generate_url_function(|_req, ctx| Ok(format!("https://cdn.example.com/{}", ctx.id)));

        assert!(tus.options.generate_url_function.is_some());
    }

    #[tokio::test]
    async fn test_tus_on_incoming_request() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let called = Arc::new(AtomicBool::new(false));
        let called_clone = called.clone();

        let tus = Tus::new().on_incoming_request(move |_req, _id| {
            let called = called_clone.clone();
            async move {
                called.store(true, Ordering::SeqCst);
            }
        });

        assert!(tus.options.on_incoming_request.is_some());
        let req = Request::default();
        tus.options.on_incoming_request.unwrap()(&req, "test-id".to_owned()).await;
        assert!(called.load(Ordering::SeqCst));
    }

    #[test]
    fn test_tus_on_incoming_request_sync() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let called = Arc::new(AtomicBool::new(false));
        let called_clone = called;

        let tus = Tus::new().on_incoming_request_sync(move |_req, _id| {
            called_clone.store(true, Ordering::SeqCst);
        });

        assert!(tus.options.on_incoming_request.is_some());
    }

    #[tokio::test]
    async fn test_tus_on_upload_create() {
        let tus =
            Tus::new().on_upload_create(|_req, _upload| async move { Ok(UploadPatch::default()) });

        assert!(tus.options.on_upload_create.is_some());
    }

    #[tokio::test]
    async fn test_tus_on_upload_finish() {
        let tus = Tus::new()
            .on_upload_finish(|_req, _upload| async move { Ok(UploadFinishPatch::default()) });

        assert!(tus.options.on_upload_finish.is_some());
    }
}
