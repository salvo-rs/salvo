use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use salvo_core::async_trait;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::{self, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tracing::warn;

use crate::checksum::is_upload_checksum_mismatch_error;
use crate::error::{TusError, TusResult};
use crate::handlers::Metadata;
use crate::stores::{
    ByteStream, DataStore, Extension, StoreInfo, UploadInfo, is_upload_size_limit_error,
};
use crate::utils::{is_safe_upload_id, sanitize_path_component};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MetaStoreInfo {
    type_name: String,
    path: String,
    bucket: Option<String>,
}

impl From<StoreInfo> for MetaStoreInfo {
    fn from(info: StoreInfo) -> Self {
        Self {
            type_name: info.type_name,
            path: info.path,
            bucket: info.bucket,
        }
    }
}

impl From<MetaStoreInfo> for StoreInfo {
    fn from(info: MetaStoreInfo) -> Self {
        Self {
            type_name: info.type_name,
            path: info.path,
            bucket: info.bucket,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MetaUpload {
    id: String,
    size: Option<u64>,
    offset: u64,
    #[serde(default, deserialize_with = "deserialize_metadata")]
    metadata: Option<HashMap<String, Option<Vec<u8>>>>,
    storage: Option<MetaStoreInfo>,
    creation_date: String,
}

// Existing separated-layout records stored UTF-8 strings. Read both that
// representation and byte arrays, but always write byte arrays losslessly.
fn deserialize_metadata<'de, D>(
    deserializer: D,
) -> Result<Option<HashMap<String, Option<Vec<u8>>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Text(String),
        Bytes(Vec<u8>),
    }

    let metadata = Option::<HashMap<String, Option<Value>>>::deserialize(deserializer)?;
    Ok(metadata.map(|values| {
        values
            .into_iter()
            .map(|(key, value)| {
                let bytes = value.map(|value| match value {
                    Value::Text(text) => text.into_bytes(),
                    Value::Bytes(bytes) => bytes,
                });
                (key, bytes)
            })
            .collect()
    }))
}

impl From<UploadInfo> for MetaUpload {
    fn from(info: UploadInfo) -> Self {
        Self {
            id: info.id,
            size: info.size,
            offset: info.offset.unwrap_or(0),
            metadata: info.metadata.map(|m| m.0),
            storage: info.storage.map(MetaStoreInfo::from),
            creation_date: info.creation_date,
        }
    }
}

impl From<MetaUpload> for UploadInfo {
    fn from(info: MetaUpload) -> Self {
        Self {
            id: info.id,
            size: info.size,
            offset: Some(info.offset),
            metadata: info.metadata.map(Metadata),
            storage: info.storage.map(StoreInfo::from),
            creation_date: info.creation_date,
        }
    }
}

/// Disk-backed storage for tus uploads.
///
/// Payloads, metadata and temporary metadata live in separate `data`, `metadata`
/// and `metadata-tmp` directories below the configured root. Legacy flat layouts
/// are deliberately not auto-discovered: user-uploaded JSON cannot be trusted as
/// metadata. Stop uploads and explicitly migrate trusted records and their storage
/// paths before reusing a legacy directory.
///
/// Metadata values in separated-layout JSON records are written as byte arrays.
/// Records using the previous UTF-8 string representation remain readable;
/// writing them upgrades their representation. Older versions cannot read the
/// byte arrays, so do not share a store with an older writer or downgrade without
/// migrating the records. Invalid bytes lost by older versions cannot be recovered.
///
/// Completing an upload commits its offset before attempting the optional final
/// filename. Naming is best effort: use the returned storage path, which may
/// remain the internal filename after an I/O failure. The source is retained
/// until metadata refers to the complete destination. Cancellation can leave
/// extra files, but the committed upload remains readable; this is not a
/// multi-file transaction or a guarantee of durability across power loss.
#[derive(Debug, Clone)]
pub struct DiskStore {
    root: PathBuf,
    expiration: Option<std::time::Duration>,
    max_uploads: Option<usize>,
    create_gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    checkpoint: Option<std::sync::Arc<CancellationCheckpoint>>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitStage {
    ChunkAccepted,
    DataFlushed,
    MetadataWritten,
    MetadataCommitted,
    DestinationRetained,
    DestinationCommitted,
    SourceRemoved,
}

#[cfg(test)]
#[derive(Debug)]
struct CancellationCheckpoint {
    stage: CommitStage,
    entered: tokio::sync::Notify,
}

impl Default for DiskStore {
    fn default() -> Self {
        Self::new()
    }
}

impl DiskStore {
    /// Default upper bound on active uploads stored on disk (`10_000`) to prevent
    /// unbounded metadata/inode exhaustion when `max_uploads` is not overridden.
    pub const DEFAULT_MAX_UPLOADS: usize = 10_000;

    /// Creates a disk store rooted at `./tus-upload-files` with a default active
    /// upload cap of [`Self::DEFAULT_MAX_UPLOADS`].
    ///
    /// Use [`Self::max_uploads`] to customize the cap or [`Self::without_max_uploads`]
    /// to disable the upload count cap explicitly.
    #[must_use]
    pub fn new() -> Self {
        Self {
            root: "./tus-upload-files".into(),
            expiration: None,
            max_uploads: Some(Self::DEFAULT_MAX_UPLOADS),
            create_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            checkpoint: None,
        }
    }

    /// Creates a bounded [`DiskStore`] rooted at `root` with an active-upload quota
    /// (`max_uploads`) and unfinished-upload `expiration` window configured up front.
    ///
    /// Pair with [`Tus::spawn_cleanup_task`](crate::Tus::spawn_cleanup_task) or
    /// [`Self::spawn_cleanup_task`] to reclaim expired partial uploads periodically in the
    /// background.
    #[must_use]
    pub fn with_limits(
        root: impl Into<PathBuf>,
        max_uploads: usize,
        expiration: std::time::Duration,
    ) -> Self {
        Self::new()
            .disk_root(root)
            .max_uploads(max_uploads)
            .expiration(expiration)
    }

    /// Sets the local disk root directory where uploaded files are written.
    ///
    /// Defaults to `./tus-upload-files`.
    #[must_use]
    pub fn disk_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = root.into();
        self
    }

    /// Sets the expiration window for unfinished uploads and enables
    /// [`Extension::Expiration`] when `expiration` is non-zero.
    ///
    /// Passing [`std::time::Duration::ZERO`] disables upload expiration.
    #[must_use]
    pub fn expiration(mut self, expiration: std::time::Duration) -> Self {
        self.expiration = (!expiration.is_zero()).then_some(expiration);
        self
    }

    /// Sets an upper bound on the number of active uploads stored on disk.
    ///
    /// Defaults to [`Self::DEFAULT_MAX_UPLOADS`]. When [`DataStore::create`] is
    /// called at or above `max_uploads`, creation is rejected with
    /// [`TusError::PayloadTooLarge`]. The [`Tus`](crate::Tus) `POST` creation
    /// handler (and [`Self::create_with_locker`]) sweeps expired unfinished
    /// uploads under [`Locker`](crate::Locker) protection before retrying once.
    #[must_use]
    pub fn max_uploads(mut self, max_uploads: usize) -> Self {
        self.max_uploads = Some(max_uploads);
        self
    }

    /// Removes the active upload count limit from this [`DiskStore`].
    #[must_use]
    pub fn without_max_uploads(mut self) -> Self {
        self.max_uploads = None;
        self
    }

    /// Creates a new upload record, sweeping expired unfinished uploads under `locker`
    /// protection first if [`Self::max_uploads`] is currently reached.
    pub async fn create_with_locker(
        &self,
        file: UploadInfo,
        locker: &dyn crate::Locker,
    ) -> TusResult<UploadInfo> {
        match self.create(file.clone()).await {
            Err(TusError::PayloadTooLarge)
                if self.expiration.is_some()
                    && self
                        .sweep_expired(locker)
                        .await
                        .is_ok_and(|removed| removed > 0) =>
            {
                self.create(file).await
            }
            other => other,
        }
    }

    /// Spawns a background task that periodically sweeps expired unfinished uploads
    /// from this [`DiskStore`], coordinating per-upload locks through `locker`.
    ///
    /// Call [`JoinHandle::abort`](tokio::task::JoinHandle::abort) on the returned
    /// handle to stop the task during shutdown. Passing
    /// [`std::time::Duration::ZERO`] clamps the sweep interval to `100ms`.
    #[must_use]
    pub fn spawn_cleanup_task(
        &self,
        locker: std::sync::Arc<dyn crate::Locker>,
        interval: std::time::Duration,
    ) -> tokio::task::JoinHandle<()> {
        let store = self.clone();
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
                if let Err(err) = store.sweep_expired(locker.as_ref()).await {
                    warn!(error = %err, "periodic tus disk store expired-upload sweep failed");
                }
            }
        })
    }

    #[cfg(test)]
    async fn at_commit_stage(&self, stage: CommitStage) {
        if let Some(checkpoint) = &self.checkpoint
            && checkpoint.stage == stage
        {
            checkpoint.entered.notify_one();
            std::future::pending::<()>().await;
        }
    }

    async fn ensure_root(&self) -> TusResult<()> {
        for directory in ["data", "metadata", "metadata-tmp"] {
            fs::create_dir_all(self.root.join(directory))
                .await
                .map_err(|e| TusError::Internal(e.to_string()))?;
        }
        Ok(())
    }

    fn data_path(&self, id: &str) -> PathBuf {
        self.root.join("data").join(format!("{id}.bin"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.root.join("metadata").join(format!("{id}.json"))
    }

    fn meta_tmp_path(&self, id: &str) -> PathBuf {
        self.root
            .join("metadata-tmp")
            .join(format!("{id}.json.tmp"))
    }

    fn ensure_safe_upload_id(id: &str) -> TusResult<()> {
        if is_safe_upload_id(id) {
            Ok(())
        } else {
            Err(TusError::FileIdError)
        }
    }

    fn absolute_normalized_path(path: &Path) -> Option<PathBuf> {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().ok()?.join(path)
        };

        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
                Component::RootDir => normalized.push(component.as_os_str()),
                Component::CurDir => {}
                Component::Normal(part) => normalized.push(part),
                Component::ParentDir => {
                    if !normalized.pop() {
                        return None;
                    }
                }
            }
        }
        Some(normalized)
    }

    fn path_is_within_root(&self, path: &Path) -> bool {
        let Some(root) = Self::absolute_normalized_path(&self.root.join("data")) else {
            return false;
        };
        let Some(path) = Self::absolute_normalized_path(path) else {
            return false;
        };
        path.starts_with(root)
    }

    fn resolve_data_path(&self, id: &str, storage: Option<&MetaStoreInfo>) -> PathBuf {
        if let Some(path) = storage
            .map(|info| PathBuf::from(&info.path))
            .filter(|path| self.path_is_within_root(path))
        {
            path
        } else {
            if storage.is_some() {
                warn!("ignored unsafe tus disk storage path: id={id}");
            }
            self.data_path(id)
        }
    }

    async fn existing_path_is_within_root(&self, path: &Path) -> bool {
        if !self.path_is_within_root(path) {
            return false;
        }

        let metadata = match fs::symlink_metadata(path).await {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        };
        if metadata.file_type().is_symlink() {
            return false;
        }

        let Ok(root) = fs::canonicalize(self.root.join("data")).await else {
            return false;
        };
        let Ok(path) = fs::canonicalize(path).await else {
            return false;
        };
        path.starts_with(root)
    }

    async fn resolve_existing_data_path(
        &self,
        id: &str,
        storage: Option<&MetaStoreInfo>,
    ) -> TusResult<PathBuf> {
        let path = self.resolve_data_path(id, storage);
        if self.existing_path_is_within_root(&path).await {
            return Ok(path);
        }

        let fallback = self.data_path(id);
        if fallback != path && self.existing_path_is_within_root(&fallback).await {
            warn!("fell back from unsafe tus disk storage path: id={id}");
            return Ok(fallback);
        }

        Err(TusError::Internal("unsafe disk storage path".into()))
    }

    async fn resolve_meta_data_path(&self, meta: &mut MetaUpload) -> TusResult<PathBuf> {
        let path = self
            .resolve_existing_data_path(&meta.id, meta.storage.as_ref())
            .await?;
        if let Some(storage) = &mut meta.storage {
            storage.path = path.to_string_lossy().into_owned();
        }
        Ok(path)
    }

    fn metadata_value(meta: &MetaUpload, key: &str) -> Option<String> {
        meta.metadata
            .as_ref()
            .and_then(|m| m.get(key))
            .and_then(|v| v.as_deref())
            .and_then(|value| std::str::from_utf8(value).ok())
            .map(str::to_owned)
    }

    fn sanitize_filename(name: &str) -> Option<String> {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.contains('\0')
            || trimmed.chars().any(|c| c.is_ascii_control())
        {
            return None;
        }
        let file_name = Path::new(trimmed)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())?;
        sanitize_path_component(&file_name).map(str::to_owned)
    }

    fn filename_from_meta(meta: &MetaUpload) -> Option<String> {
        Self::metadata_value(meta, "filename").and_then(|name| Self::sanitize_filename(&name))
    }

    fn extension_from_filetype(meta: &MetaUpload) -> Option<String> {
        let filetype = Self::metadata_value(meta, "filetype")?;
        let subtype = filetype.split_once('/')?.1;
        sanitize_path_component(subtype).map(str::to_owned)
    }

    fn desired_filename(meta: &MetaUpload) -> Option<String> {
        if let Some(mut name) = Self::filename_from_meta(meta) {
            if Path::new(&name).extension().is_none()
                && let Some(ext) = Self::extension_from_filetype(meta)
            {
                name = format!("{name}.{ext}");
            }
            return Some(name);
        }
        Self::extension_from_filetype(meta).map(|ext| format!("{}.{}", meta.id, ext))
    }

    fn with_id_suffix(name: &str, id: &str) -> String {
        let path = Path::new(name);
        match (path.file_stem(), path.extension()) {
            (Some(stem), Some(ext)) => {
                format!(
                    "{}-{}.{}",
                    stem.to_string_lossy(),
                    id,
                    ext.to_string_lossy()
                )
            }
            (Some(stem), None) => format!("{}-{}", stem.to_string_lossy(), id),
            _ => format!("{name}-{id}"),
        }
    }

    async fn retain_file_no_replace(source: &Path, target: &Path) -> io::Result<bool> {
        match fs::hard_link(source, target).await {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(err) => {
                tracing::debug!(
                    error = ?err,
                    source = %source.display(),
                    target = %target.display(),
                    "hard link finalization unavailable, falling back to copy"
                );
                Self::copy_file_no_replace(source, target).await
            }
        }
    }

    async fn copy_file_no_replace(source: &Path, target: &Path) -> io::Result<bool> {
        // Keep the committed source throughout the fallback copy. A cancelled
        // copy may leave a partial destination, which later attempts must treat
        // as a collision, never as an already-completed copy of this upload.
        let mut source_file = fs::File::open(source).await?;
        let mut target_file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .await
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(err) => return Err(err),
        };

        if let Err(err) = tokio::io::copy(&mut source_file, &mut target_file).await {
            let _ = fs::remove_file(target).await;
            return Err(err);
        }
        if let Err(err) = target_file.sync_all().await {
            let _ = fs::remove_file(target).await;
            return Err(err);
        }
        Ok(true)
    }

    async fn try_finalize_if_complete(&self, meta: &mut MetaUpload) {
        let Some(size) = meta.size else {
            return;
        };
        if meta.offset != size {
            return;
        }
        let Some(file_name) = Self::desired_filename(meta) else {
            return;
        };

        let current_path = match self.resolve_meta_data_path(meta).await {
            Ok(path) => path,
            Err(err) => {
                warn!(
                    "finalize upload path validation failed: id={}, error={}",
                    meta.id, err
                );
                return;
            }
        };
        // A completed upload may already use the primary or fallback name.
        // Do not rename it again when an empty PATCH retries completion.
        if current_path != self.data_path(&meta.id) {
            return;
        }
        let dir = current_path.parent().unwrap_or(self.root.as_path());
        let fallback = Self::with_id_suffix(&file_name, &meta.id);
        let candidates = [dir.join(&file_name), dir.join(fallback)];
        for target_path in candidates {
            if target_path == current_path {
                return;
            }
            match Self::retain_file_no_replace(&current_path, &target_path).await {
                Ok(true) => {
                    #[cfg(test)]
                    self.at_commit_stage(CommitStage::DestinationRetained).await;
                    let mut finalized = meta.clone();
                    let storage = finalized.storage.get_or_insert_with(|| MetaStoreInfo {
                        type_name: "file".to_owned(),
                        path: target_path.to_string_lossy().into_owned(),
                        bucket: None,
                    });
                    storage.path = target_path.to_string_lossy().into_owned();
                    if let Err(err) = self.write_meta_atomic(&finalized).await {
                        // The completed offset and original path are already
                        // committed. Naming is best effort; keep that valid
                        // record and remove only our uncommitted destination.
                        let _ = fs::remove_file(&target_path).await;
                        warn!(
                            "finalize upload metadata failed: id={}, error={}",
                            meta.id, err
                        );
                        return;
                    }
                    *meta = finalized;
                    #[cfg(test)]
                    self.at_commit_stage(CommitStage::DestinationCommitted)
                        .await;
                    // Never unlink the source before metadata points to the
                    // complete destination. Cancellation between these steps
                    // can leave an extra link/copy, but cannot strand the upload.
                    // In particular, do not delete the destination in a Drop
                    // guard: a cancelled metadata rename may have committed.
                    if let Err(err) = fs::remove_file(&current_path).await {
                        warn!(
                            "finalize upload source cleanup failed: id={}, error={}",
                            meta.id, err
                        );
                    }
                    #[cfg(test)]
                    self.at_commit_stage(CommitStage::SourceRemoved).await;
                    return;
                }
                Ok(false) => {}
                Err(err) => {
                    warn!("finalize upload move failed: id={}, error={}", meta.id, err);
                    return;
                }
            }
        }
    }

    async fn read_meta(&self, id: &str) -> TusResult<MetaUpload> {
        Self::ensure_safe_upload_id(id)?;
        let path = self.meta_path(id);
        let bytes = fs::read(path).await.map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => TusError::NotFound,
            _ => TusError::Internal(e.to_string()),
        })?;
        let meta = serde_json::from_slice::<MetaUpload>(&bytes)
            .map_err(|e| TusError::Internal(format!("invalid meta json: {e}")))?;
        Self::ensure_safe_upload_id(&meta.id)?;
        if meta.id != id {
            return Err(TusError::Internal("metadata upload ID mismatch".into()));
        }
        Ok(meta)
    }

    async fn write_meta_atomic(&self, meta: &MetaUpload) -> TusResult<()> {
        let id = &meta.id;
        Self::ensure_safe_upload_id(id)?;
        let tmp = self.meta_tmp_path(id);
        let final_path = self.meta_path(id);

        let json = serde_json::to_vec(meta)
            .map_err(|e| TusError::Internal(format!("serialize meta json: {e}")))?;

        fs::write(&tmp, json)
            .await
            .map_err(|e| TusError::Internal(e.to_string()))?;
        #[cfg(test)]
        self.at_commit_stage(CommitStage::MetadataWritten).await;

        // Rename replaces an existing file on Windows as well as Unix. Keep
        // the destination intact if replacing the temporary file fails.
        fs::rename(&tmp, &final_path)
            .await
            .map_err(|e| TusError::Internal(format!("rename meta tmp: {e}")))?;
        #[cfg(test)]
        self.at_commit_stage(CommitStage::MetadataCommitted).await;

        Ok(())
    }

    async fn remove_meta_owned_files(&self, id: &str, mut meta: MetaUpload) -> TusResult<bool> {
        let data_path = self.resolve_meta_data_path(&mut meta).await?;
        let meta_path = self.meta_path(id);
        let mut removed = false;

        match fs::remove_file(&data_path).await {
            Ok(_) => removed = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(TusError::Internal(e.to_string())),
        }

        match fs::remove_file(&meta_path).await {
            Ok(_) => removed = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(TusError::Internal(e.to_string())),
        }

        Ok(removed)
    }

    async fn remove_if_still_expired(&self, id: &str) -> TusResult<bool> {
        let meta = match self.read_meta(id).await {
            Ok(meta) => meta,
            Err(TusError::NotFound) => return Ok(false),
            Err(err) => return Err(err),
        };
        let info: UploadInfo = meta.clone().into();
        if crate::handlers::upload_expiration(self, &info)
            .is_none_or(|expires_at| chrono::Utc::now() <= expires_at)
        {
            return Ok(false);
        }
        self.remove_meta_owned_files(id, meta).await
    }

    async fn count_stored_uploads(&self) -> TusResult<usize> {
        let mut entries = match fs::read_dir(self.root.join("metadata")).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(TusError::Internal(err.to_string())),
        };
        let mut count = 0usize;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|err| TusError::Internal(err.to_string()))?
        {
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(TusError::Internal(err.to_string())),
            };
            if !file_type.is_file() {
                continue;
            }
            let file_name = entry.file_name();
            if file_name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .is_some_and(is_safe_upload_id)
            {
                count = count.saturating_add(1);
            }
        }
        Ok(count)
    }

    async fn sweep_expired(&self, locker: &dyn crate::Locker) -> TusResult<u32> {
        if self.expiration.is_none() {
            return Ok(0);
        }

        let mut entries = match fs::read_dir(self.root.join("metadata")).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(TusError::Internal(err.to_string())),
        };

        let mut removed = 0u32;

        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|err| TusError::Internal(err.to_string()))?
        {
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(TusError::Internal(err.to_string())),
            };
            if !file_type.is_file() {
                continue;
            }

            let file_name = entry.file_name();
            let Some(id) = file_name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
            else {
                continue;
            };
            if !is_safe_upload_id(id) {
                continue;
            }

            let meta = match self.read_meta(id).await {
                Ok(meta) => meta,
                Err(TusError::NotFound) => continue,
                Err(err) => {
                    warn!(id, error = %err, "skipping unreadable tus metadata during expiration sweep");
                    continue;
                }
            };

            let info: UploadInfo = meta.into();
            if crate::handlers::upload_expiration(self, &info)
                .is_none_or(|expires_at| chrono::Utc::now() <= expires_at)
            {
                continue;
            }

            let _guard = match locker.write_lock(id).await {
                Ok(guard) => guard,
                Err(err) => {
                    warn!(id, error = %err, "failed to lock expired tus upload for cleanup");
                    continue;
                }
            };

            match self.remove_if_still_expired(id).await {
                Ok(true) => removed = removed.saturating_add(1),
                Ok(false) => {}
                Err(err) => {
                    warn!(id, error = %err, "failed to remove expired tus upload");
                }
            }
        }

        Ok(removed)
    }
}

#[async_trait]
impl DataStore for DiskStore {
    /// Extensions supported by `DiskStore`.
    fn extensions(&self) -> HashSet<Extension> {
        let mut support_extensions = HashSet::new();
        support_extensions.insert(Extension::Creation);
        support_extensions.insert(Extension::CreationDeferLength);
        support_extensions.insert(Extension::CreationWithUpload);
        support_extensions.insert(Extension::Termination);
        support_extensions.insert(Extension::Checksum);
        if self.expiration.is_some() {
            support_extensions.insert(Extension::Expiration);
        }
        support_extensions
    }

    async fn create(&self, file: UploadInfo) -> TusResult<UploadInfo> {
        Self::ensure_safe_upload_id(&file.id)?;
        self.ensure_root().await?;

        let _create_guard = if self.max_uploads.is_some() {
            Some(self.create_gate.lock().await)
        } else {
            None
        };

        if let Some(max_uploads) = self.max_uploads {
            // Preserve duplicate-ID collision errors before checking capacity.
            match fs::symlink_metadata(self.meta_path(&file.id)).await {
                Ok(_) => return Err(TusError::Internal("upload ID already exists".into())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(TusError::Internal(error.to_string())),
            }
            let active = self.count_stored_uploads().await?;
            if active >= max_uploads {
                return Err(TusError::PayloadTooLarge);
            }
        }

        let data_path = self.data_path(&file.id);
        let mut upload = file;
        upload.storage = Some(StoreInfo {
            type_name: "file".to_owned(),
            path: data_path.to_string_lossy().into_owned(),
            bucket: None,
        });

        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&data_path)
            .await
            .map_err(|e| TusError::Internal(e.to_string()))?;

        // The internal payload name is also our creation reservation. A
        // completed payload may have moved away from it, but its metadata
        // still owns this ID. Check after create_new so another creator cannot
        // finish and release that name between our check and reservation.
        let collision = match fs::symlink_metadata(self.meta_path(&upload.id)).await {
            Ok(_) => Some(TusError::Internal("upload ID already exists".into())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => Some(TusError::Internal(error.to_string())),
        };
        if let Some(error) = collision {
            if let Err(cleanup_error) = fs::remove_file(&data_path).await {
                warn!(id = %upload.id, error = %cleanup_error, "failed to remove rejected upload reservation");
            }
            return Err(error);
        }

        let mut meta = MetaUpload::from(upload);
        if let Err(err) = self.write_meta_atomic(&meta).await {
            let _ = fs::remove_file(&data_path).await;
            return Err(err);
        }

        self.try_finalize_if_complete(&mut meta).await;
        Ok(meta.into())
    }

    async fn remove(&self, id: &str) -> TusResult<()> {
        Self::ensure_safe_upload_id(id)?;
        self.ensure_root().await?;

        // Final filenames can look like another upload's internal payload name.
        // Only a matching metadata record establishes ownership of the file.
        let meta = self.read_meta(id).await?;
        if self.remove_meta_owned_files(id, meta).await? {
            Ok(())
        } else {
            Err(TusError::NotFound)
        }
    }

    async fn write(&self, id: &str, offset: u64, stream: ByteStream) -> TusResult<u64> {
        use std::io::SeekFrom;

        use futures_util::StreamExt;

        Self::ensure_safe_upload_id(id)?;
        self.ensure_root().await?;

        let mut meta = self.read_meta(id).await?;
        if meta.offset != offset {
            return Err(TusError::OffsetMismatch {
                expected: meta.offset,
                got: offset,
            });
        }

        let path = self.resolve_meta_data_path(&mut meta).await?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .await
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => TusError::NotFound,
                _ => TusError::Internal(e.to_string()),
            })?;

        // Metadata is the committed boundary. A cancelled write (or an older
        // failed write) may have left an uncommitted tail on disk. Remove it
        // before retrying, including retries with an empty body.
        file.set_len(offset)
            .await
            .map_err(|e| TusError::Internal(e.to_string()))?;
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|e| TusError::Internal(e.to_string()))?;

        let original_offset = offset;
        let mut stream = stream;
        let result = async {
            let mut written: u64 = 0;
            while let Some(item) = stream.next().await {
                let chunk = item.map_err(|e| {
                    if is_upload_size_limit_error(&e) {
                        TusError::PayloadTooLarge
                    } else if is_upload_checksum_mismatch_error(&e) {
                        TusError::ChecksumMismatch
                    } else {
                        TusError::Internal(e.to_string())
                    }
                })?;
                let new_offset = written
                    .checked_add(chunk.len() as u64)
                    .and_then(|w| original_offset.checked_add(w))
                    .ok_or(TusError::PayloadTooLarge)?;
                if meta.size.is_some_and(|size| new_offset > size) {
                    return Err(TusError::PayloadTooLarge);
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|e| TusError::Internal(e.to_string()))?;
                #[cfg(test)]
                self.at_commit_stage(CommitStage::ChunkAccepted).await;
                written += chunk.len() as u64;
            }

            file.flush()
                .await
                .map_err(|e| TusError::Internal(e.to_string()))?;
            #[cfg(test)]
            self.at_commit_stage(CommitStage::DataFlushed).await;
            Ok(written)
        }
        .await;
        let written = match result {
            Ok(written) => written,
            Err(error) => {
                // Roll back stream and I/O failures as well as size violations.
                // set_len waits for pending Tokio file writes before truncating.
                if let Err(rollback_error) = file.set_len(original_offset).await {
                    warn!(id, error = %rollback_error, "failed to roll back tus upload data");
                }
                return Err(error);
            }
        };

        // `original_offset + written` was validated each iteration above, so this
        // cannot overflow; `saturating_add` is a belt-and-braces guard.
        meta.offset = original_offset.saturating_add(written);
        // Commit progress while the original payload is still reachable. A
        // failed commit leaves its old offset available for a normal retry.
        self.write_meta_atomic(&meta).await?;
        drop(file);
        self.try_finalize_if_complete(&mut meta).await;

        Ok(written)
    }

    async fn get_reader(&self, id: &str) -> TusResult<Option<ByteStream>> {
        use bytes::Bytes;
        use futures_util::stream;

        Self::ensure_safe_upload_id(id)?;
        self.ensure_root().await?;
        let mut meta = self.read_meta(id).await?;
        let committed_len = meta.offset;
        let path = self.resolve_meta_data_path(&mut meta).await?;
        let file = fs::File::open(path).await.map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => TusError::NotFound,
            _ => TusError::Internal(e.to_string()),
        })?;

        let reader_stream =
            stream::unfold((file, committed_len), |(mut file, remaining)| async move {
                if remaining == 0 {
                    return None;
                }
                let to_read = remaining.min(64 * 1024) as usize;
                let mut buf = vec![0u8; to_read];
                match file.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        Some((Ok(Bytes::from(buf)), (file, remaining - n as u64)))
                    }
                    Err(err) => Some((Err(err), (file, 0))),
                }
            });
        Ok(Some(Box::pin(reader_stream)))
    }

    async fn get_upload_file_info(&self, id: &str) -> TusResult<UploadInfo> {
        Self::ensure_safe_upload_id(id)?;
        self.ensure_root().await?;
        let mut meta = self.read_meta(id).await?;
        self.resolve_meta_data_path(&mut meta).await?;
        Ok(meta.into())
    }

    async fn declare_upload_length(&self, id: &str, length: u64) -> TusResult<()> {
        Self::ensure_safe_upload_id(id)?;
        self.ensure_root().await?;
        let mut meta = self.read_meta(id).await?;

        if length < meta.offset {
            return Err(TusError::PayloadTooLarge);
        }

        meta.size = Some(length);
        self.write_meta_atomic(&meta).await?;
        Ok(())
    }

    fn get_expiration(&self) -> Option<std::time::Duration> {
        self.expiration
    }

    async fn delete_expired(&self, locker: &dyn crate::Locker) -> TusResult<u32> {
        self.sweep_expired(locker).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tempfile::TempDir;

    use super::*;

    fn create_test_store() -> (DiskStore, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let store = DiskStore::new().disk_root(temp_dir.path());
        (store, temp_dir)
    }

    fn create_test_upload_info(id: &str) -> UploadInfo {
        UploadInfo {
            id: id.to_owned(),
            size: Some(1024),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01T00:00:00Z".to_owned(),
        }
    }

    #[tokio::test]
    async fn task_cancellation_at_commit_boundaries_allows_same_id_retry() {
        use std::sync::Arc;
        use std::time::Duration;

        use bytes::Bytes;
        use futures_util::stream;

        for stage in [
            CommitStage::ChunkAccepted,
            CommitStage::DataFlushed,
            CommitStage::MetadataWritten,
            CommitStage::MetadataCommitted,
            CommitStage::DestinationRetained,
            CommitStage::DestinationCommitted,
            CommitStage::SourceRemoved,
        ] {
            let (store, directory) = create_test_store();
            let id = format!("cancel-{stage:?}");
            let mut upload = create_test_upload_info(&id);
            upload.size = Some(12);
            upload.metadata = Some(Metadata(HashMap::from([(
                "filename".into(),
                Some(b"completed.txt".to_vec()),
            )])));
            store.create(upload).await.unwrap();
            store
                .write(
                    &id,
                    0,
                    Box::pin(stream::iter([Ok(Bytes::from_static(b"prefix"))])),
                )
                .await
                .unwrap();
            fs::write(directory.path().join("data/unrelated.bin"), b"unrelated")
                .await
                .unwrap();

            let checkpoint = Arc::new(CancellationCheckpoint {
                stage,
                entered: tokio::sync::Notify::new(),
            });
            let mut pausing_store = store.clone();
            pausing_store.checkpoint = Some(checkpoint.clone());
            let write_id = id.clone();
            let task = tokio::spawn(async move {
                pausing_store
                    .write(
                        &write_id,
                        6,
                        Box::pin(stream::iter([Ok(Bytes::from_static(b"oldold"))])),
                    )
                    .await
            });
            tokio::time::timeout(Duration::from_secs(3), checkpoint.entered.notified())
                .await
                .unwrap_or_else(|_| panic!("did not reach {stage:?}"));
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());

            // Reopen and immediately issue the next request for the same ID. Read the
            // committed offset instead of assuming that a cancelled request did not commit.
            let reopened = DiskStore::new().disk_root(directory.path());
            let committed = reopened
                .get_upload_file_info(&id)
                .await
                .unwrap()
                .offset
                .unwrap();
            let (retry, expected): (ByteStream, &[u8]) = match committed {
                6 => (
                    Box::pin(stream::iter([Ok(Bytes::from_static(b"suffix"))])),
                    b"prefixsuffix",
                ),
                12 => (Box::pin(stream::empty()), b"prefixoldold"),
                offset => panic!("unexpected committed offset {offset} at {stage:?}"),
            };
            reopened.write(&id, committed, retry).await.unwrap();
            let info = reopened.get_upload_file_info(&id).await.unwrap();
            assert_eq!(info.offset, Some(12), "{stage:?}");
            let path = info.storage.unwrap().path;
            assert_eq!(fs::read(&path).await.unwrap(), expected, "{stage:?}");
            reopened
                .write(&id, 12, Box::pin(stream::empty()))
                .await
                .unwrap();
            assert_eq!(
                reopened
                    .get_upload_file_info(&id)
                    .await
                    .unwrap()
                    .storage
                    .unwrap()
                    .path,
                path
            );
            assert_eq!(
                fs::read(directory.path().join("data/unrelated.bin"))
                    .await
                    .unwrap(),
                b"unrelated"
            );
        }
    }

    #[test]
    fn test_disk_store_new() {
        let store = DiskStore::new();
        assert_eq!(store.root, PathBuf::from("./tus-upload-files"));
    }

    #[test]
    fn test_disk_store_disk_root() {
        let store = DiskStore::new().disk_root("/custom/path");
        assert_eq!(store.root, PathBuf::from("/custom/path"));
    }

    #[test]
    fn test_disk_store_data_path() {
        let store = DiskStore::new().disk_root("/uploads");
        let path = store.data_path("test-id");
        assert_eq!(path, PathBuf::from("/uploads/data/test-id.bin"));
    }

    #[test]
    fn test_disk_store_meta_path() {
        let store = DiskStore::new().disk_root("/uploads");
        let path = store.meta_path("test-id");
        assert_eq!(path, PathBuf::from("/uploads/metadata/test-id.json"));
    }

    #[test]
    fn test_disk_store_meta_tmp_path() {
        let store = DiskStore::new().disk_root("/uploads");
        let path = store.meta_tmp_path("test-id");
        assert_eq!(
            path,
            PathBuf::from("/uploads/metadata-tmp/test-id.json.tmp")
        );
    }

    #[test]
    fn test_disk_store_extensions() {
        let store = DiskStore::new();
        let extensions = store.extensions();

        assert!(extensions.contains(&Extension::Creation));
        assert!(extensions.contains(&Extension::CreationDeferLength));
        assert!(extensions.contains(&Extension::CreationWithUpload));
        assert!(extensions.contains(&Extension::Termination));
        assert!(!extensions.contains(&Extension::Expiration));
        assert!(!extensions.contains(&Extension::Concatenation));
    }

    #[test]
    fn test_disk_store_has_extension() {
        let store = DiskStore::new();

        assert!(store.has_extension(Extension::Creation));
        assert!(store.has_extension(Extension::Termination));
        assert!(!store.has_extension(Extension::Expiration));
    }

    #[test]
    fn test_sanitize_filename_valid() {
        assert_eq!(
            DiskStore::sanitize_filename("test.txt"),
            Some("test.txt".to_owned())
        );
        assert_eq!(
            DiskStore::sanitize_filename("  test.txt  "),
            Some("test.txt".to_owned())
        );
        assert_eq!(
            DiskStore::sanitize_filename("/path/to/file.txt"),
            Some("file.txt".to_owned())
        );
        assert_eq!(DiskStore::sanitize_filename("a"), Some("a".to_owned()));
    }

    #[test]
    fn test_sanitize_filename_invalid() {
        assert_eq!(DiskStore::sanitize_filename(""), None);
        assert_eq!(DiskStore::sanitize_filename("   "), None);
        assert_eq!(DiskStore::sanitize_filename("."), None);
        assert_eq!(DiskStore::sanitize_filename(".."), None);
        for bad in [
            "file:ads.txt",
            "file\0.txt",
            "file\n.txt",
            "bad<name>.txt",
            "bad\"name\".txt",
            "bad|name?.txt",
            "bad*.txt",
            "trailing.",
            "trailing. ",
            "CON",
            "CON.txt",
            "/path/to/NUL.log",
            "COM1",
            "lpt9.bin",
        ] {
            assert_eq!(
                DiskStore::sanitize_filename(bad),
                None,
                "expected invalid filename to be rejected: {bad}"
            );
        }
    }

    #[test]
    fn test_filename_from_meta_with_filename() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert(
                    "filename".to_owned(),
                    Some("document.pdf".as_bytes().to_vec()),
                );
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(
            DiskStore::filename_from_meta(&meta),
            Some("document.pdf".to_owned())
        );
    }

    #[test]
    fn test_filename_from_meta_without_filename() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(DiskStore::filename_from_meta(&meta), None);
    }

    #[test]
    fn test_extension_from_filetype() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert(
                    "filetype".to_owned(),
                    Some("application/pdf".as_bytes().to_vec()),
                );
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(
            DiskStore::extension_from_filetype(&meta),
            Some("pdf".to_owned())
        );
    }

    #[test]
    fn test_extension_from_filetype_image() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert("filetype".to_owned(), Some("image/png".as_bytes().to_vec()));
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(
            DiskStore::extension_from_filetype(&meta),
            Some("png".to_owned())
        );
    }

    #[test]
    fn test_extension_from_filetype_invalid() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert("filetype".to_owned(), Some("invalid".as_bytes().to_vec()));
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(DiskStore::extension_from_filetype(&meta), None);
    }

    #[test]
    fn test_extension_from_filetype_empty_subtype() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert(
                    "filetype".to_owned(),
                    Some("application/".as_bytes().to_vec()),
                );
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(DiskStore::extension_from_filetype(&meta), None);
    }

    #[test]
    fn test_extension_from_filetype_rejects_path_components() {
        for filetype in [
            "image/..\\..\\target",
            "image/../../target",
            "image/C:target",
            "image/png\0target",
        ] {
            let meta = MetaUpload {
                id: "test-id".to_owned(),
                size: Some(1024),
                offset: 0,
                metadata: Some({
                    let mut m = HashMap::new();
                    m.insert("filetype".to_owned(), Some(filetype.as_bytes().to_vec()));
                    m
                }),
                storage: None,
                creation_date: "2024-01-01".to_owned(),
            };
            assert_eq!(DiskStore::extension_from_filetype(&meta), None);
        }
    }

    #[test]
    fn test_desired_filename_with_name_and_extension() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert(
                    "filename".to_owned(),
                    Some("document.pdf".as_bytes().to_vec()),
                );
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(
            DiskStore::desired_filename(&meta),
            Some("document.pdf".to_owned())
        );
    }

    #[test]
    fn test_desired_filename_with_name_without_extension() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert("filename".to_owned(), Some("document".as_bytes().to_vec()));
                m.insert(
                    "filetype".to_owned(),
                    Some("application/pdf".as_bytes().to_vec()),
                );
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(
            DiskStore::desired_filename(&meta),
            Some("document.pdf".to_owned())
        );
    }

    #[test]
    fn test_desired_filename_only_filetype() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert("filetype".to_owned(), Some("image/png".as_bytes().to_vec()));
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(
            DiskStore::desired_filename(&meta),
            Some("test-id.png".to_owned())
        );
    }

    #[test]
    fn test_desired_filename_no_metadata() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: 0,
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        assert_eq!(DiskStore::desired_filename(&meta), None);
    }

    #[test]
    fn test_with_id_suffix_with_extension() {
        assert_eq!(
            DiskStore::with_id_suffix("file.txt", "abc123"),
            "file-abc123.txt"
        );
    }

    #[test]
    fn test_with_id_suffix_without_extension() {
        assert_eq!(DiskStore::with_id_suffix("file", "abc123"), "file-abc123");
    }

    #[test]
    fn test_with_id_suffix_complex_name() {
        assert_eq!(
            DiskStore::with_id_suffix("my.file.name.txt", "abc123"),
            "my.file.name-abc123.txt"
        );
    }

    #[test]
    fn test_resolve_data_path_with_storage() {
        let (store, temp_dir) = create_test_store();
        let stored_path = temp_dir.path().join("data/file.bin");
        let storage = Some(MetaStoreInfo {
            type_name: "file".to_owned(),
            path: stored_path.to_string_lossy().into_owned(),
            bucket: None,
        });
        let path = store.resolve_data_path("test-id", storage.as_ref());
        assert_eq!(path, stored_path);
    }

    #[test]
    fn test_resolve_data_path_rejects_storage_outside_root() {
        let (store, outside_dir) = create_test_store();
        let outside_path = outside_dir.path().join("..").join("outside.bin");
        let storage = Some(MetaStoreInfo {
            type_name: "file".to_owned(),
            path: outside_path.to_string_lossy().into_owned(),
            bucket: None,
        });

        let path = store.resolve_data_path("test-id", storage.as_ref());
        assert_eq!(path, store.data_path("test-id"));
    }

    #[test]
    fn test_resolve_data_path_without_storage() {
        let store = DiskStore::new().disk_root("/uploads");
        let path = store.resolve_data_path("test-id", None);
        assert_eq!(path, PathBuf::from("/uploads/data/test-id.bin"));
    }

    #[test]
    fn test_meta_store_info_from_store_info() {
        let store_info = StoreInfo {
            type_name: "disk".to_owned(),
            path: "/path/to/file".to_owned(),
            bucket: Some("bucket".to_owned()),
        };
        let meta_info: MetaStoreInfo = store_info.into();
        assert_eq!(meta_info.type_name, "disk");
        assert_eq!(meta_info.path, "/path/to/file");
        assert_eq!(meta_info.bucket, Some("bucket".to_owned()));
    }

    #[test]
    fn test_store_info_from_meta_store_info() {
        let meta_info = MetaStoreInfo {
            type_name: "disk".to_owned(),
            path: "/path/to/file".to_owned(),
            bucket: None,
        };
        let store_info: StoreInfo = meta_info.into();
        assert_eq!(store_info.type_name, "disk");
        assert_eq!(store_info.path, "/path/to/file");
        assert_eq!(store_info.bucket, None);
    }

    #[test]
    fn test_meta_upload_from_upload_info() {
        let upload_info = UploadInfo {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: Some(512),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        let meta: MetaUpload = upload_info.into();
        assert_eq!(meta.id, "test-id");
        assert_eq!(meta.size, Some(1024));
        assert_eq!(meta.offset, 512);
    }

    #[test]
    fn test_meta_upload_from_upload_info_no_offset() {
        let upload_info = UploadInfo {
            id: "test-id".to_owned(),
            size: Some(1024),
            offset: None,
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        let meta: MetaUpload = upload_info.into();
        assert_eq!(meta.offset, 0); // defaults to 0
    }

    #[test]
    fn test_upload_info_from_meta_upload() {
        let meta = MetaUpload {
            id: "test-id".to_owned(),
            size: Some(2048),
            offset: 1024,
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        let upload_info: UploadInfo = meta.into();
        assert_eq!(upload_info.id, "test-id");
        assert_eq!(upload_info.size, Some(2048));
        assert_eq!(upload_info.offset, Some(1024));
    }

    #[tokio::test]
    async fn payload_json_cannot_impersonate_metadata() {
        use bytes::Bytes;
        use futures_util::stream;

        for filename in ["phantom.json", "phantom.json.tmp", "phantom.bin"] {
            let (store, _directory) = create_test_store();
            let forged =
                serde_json::to_vec(&MetaUpload::from(create_test_upload_info("different")))
                    .unwrap();
            let mut upload = create_test_upload_info("real");
            upload.size = Some(forged.len() as u64);
            upload.metadata = Some(Metadata(HashMap::from([(
                "filename".into(),
                Some(filename.as_bytes().to_vec()),
            )])));
            store.create(upload).await.unwrap();
            store
                .write("real", 0, Box::pin(stream::iter([Ok(Bytes::from(forged))])))
                .await
                .unwrap();
            assert!(matches!(
                store.get_upload_file_info("phantom").await,
                Err(TusError::NotFound)
            ));
            assert_eq!(store.get_upload_file_info("real").await.unwrap().id, "real");
        }
    }

    #[tokio::test]
    async fn metadata_rejects_mismatched_and_unsafe_ids() {
        let (store, directory) = create_test_store();
        store.ensure_root().await.unwrap();
        let mut meta = MetaUpload::from(create_test_upload_info("different"));
        fs::write(
            store.meta_path("requested"),
            serde_json::to_vec(&meta).unwrap(),
        )
        .await
        .unwrap();
        assert!(store.read_meta("requested").await.is_err());
        meta.id = "../escape".into();
        assert!(matches!(
            store.write_meta_atomic(&meta).await,
            Err(TusError::FileIdError)
        ));
        fs::write(
            store.meta_path("requested"),
            serde_json::to_vec(&meta).unwrap(),
        )
        .await
        .unwrap();
        assert!(matches!(
            store.read_meta("requested").await,
            Err(TusError::FileIdError)
        ));
        // Do not auto-import flat files, even if they look exactly like metadata.
        fs::write(
            directory.path().join("legacy.json"),
            serde_json::to_vec(&meta).unwrap(),
        )
        .await
        .unwrap();
        assert!(matches!(
            store.read_meta("legacy").await,
            Err(TusError::NotFound)
        ));
    }

    #[tokio::test]
    async fn test_disk_store_create_and_read() {
        let (store, _temp_dir) = create_test_store();
        let upload_info = create_test_upload_info("test-create-1");

        let created = store.create(upload_info.clone()).await.unwrap();
        assert_eq!(created.id, "test-create-1");
        assert!(created.storage.is_some());

        let info = store.get_upload_file_info("test-create-1").await.unwrap();
        assert_eq!(info.id, "test-create-1");
        assert_eq!(info.size, Some(1024));
        assert_eq!(info.offset, Some(0));
    }

    #[tokio::test]
    async fn test_disk_store_create_overwrites_custom_storage_path() {
        let (store, _temp_dir) = create_test_store();
        let outside_dir = TempDir::new().unwrap();
        let outside_path = outside_dir.path().join("outside.bin");
        let id = "test-create-storage";
        let mut upload_info = create_test_upload_info(id);
        upload_info.storage = Some(StoreInfo {
            type_name: "file".to_owned(),
            path: outside_path.to_string_lossy().into_owned(),
            bucket: None,
        });

        let created = store.create(upload_info).await.unwrap();
        assert_eq!(
            created.storage.unwrap().path,
            store.data_path(id).to_string_lossy().into_owned()
        );

        let meta = store.read_meta(id).await.unwrap();
        assert_eq!(
            meta.storage.unwrap().path,
            store.data_path(id).to_string_lossy().into_owned()
        );
    }

    #[tokio::test]
    async fn test_disk_store_create_with_deferred_size() {
        let (store, _temp_dir) = create_test_store();
        let upload_info = UploadInfo {
            id: "test-deferred".to_owned(),
            size: None, // deferred
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        let _created = store.create(upload_info).await.unwrap();
        let info = store.get_upload_file_info("test-deferred").await.unwrap();
        assert!(info.is_size_deferred());
    }

    #[tokio::test]
    async fn test_disk_store_remove() {
        let (store, _temp_dir) = create_test_store();
        let upload_info = create_test_upload_info("test-remove");

        store.create(upload_info).await.unwrap();
        store.remove("test-remove").await.unwrap();

        let result = store.get_upload_file_info("test-remove").await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TusError::NotFound));
    }

    #[tokio::test]
    async fn test_disk_store_remove_not_found() {
        let (store, _temp_dir) = create_test_store();

        let result = store.remove("non-existent").await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TusError::NotFound));
    }

    #[tokio::test]
    async fn remove_requires_valid_matching_metadata() {
        let (store, _directory) = create_test_store();
        let id = "untrusted-record";
        store.ensure_root().await.unwrap();
        fs::write(store.data_path(id), b"preserve payload")
            .await
            .unwrap();

        let mismatched =
            serde_json::to_vec(&MetaUpload::from(create_test_upload_info("other"))).unwrap();
        for record in [b"invalid json".as_slice(), mismatched.as_slice()] {
            fs::write(store.meta_path(id), record).await.unwrap();
            assert!(store.remove(id).await.is_err());
            assert_eq!(
                fs::read(store.data_path(id)).await.unwrap(),
                b"preserve payload"
            );
            assert_eq!(fs::read(store.meta_path(id)).await.unwrap(), record);
        }
    }

    #[tokio::test]
    async fn test_disk_store_create_rejects_unsafe_upload_id() {
        let (store, _temp_dir) = create_test_store();
        let upload_info = create_test_upload_info("../escape");

        let result = store.create(upload_info).await;
        assert!(matches!(result, Err(TusError::FileIdError)));
    }

    #[tokio::test]
    async fn test_disk_store_get_info_sanitizes_tampered_storage_path() {
        let (store, _temp_dir) = create_test_store();
        let outside_dir = TempDir::new().unwrap();
        let outside_path = outside_dir.path().join("outside.bin");
        fs::write(&outside_path, b"outside").await.unwrap();

        let id = "test-tamper-info";
        store.create(create_test_upload_info(id)).await.unwrap();
        let mut meta = store.read_meta(id).await.unwrap();
        meta.storage.as_mut().unwrap().path = outside_path.to_string_lossy().into_owned();
        store.write_meta_atomic(&meta).await.unwrap();

        let info = store.get_upload_file_info(id).await.unwrap();
        assert_eq!(
            info.storage.unwrap().path,
            store.data_path(id).to_string_lossy().into_owned()
        );
    }

    #[tokio::test]
    async fn test_disk_store_write_ignores_tampered_storage_path() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, _temp_dir) = create_test_store();
        let outside_dir = TempDir::new().unwrap();
        let outside_path = outside_dir.path().join("outside.bin");
        fs::write(&outside_path, b"outside").await.unwrap();

        let id = "test-tamper-write";
        let mut upload_info = create_test_upload_info(id);
        upload_info.size = Some(5);
        store.create(upload_info).await.unwrap();

        let mut meta = store.read_meta(id).await.unwrap();
        meta.storage.as_mut().unwrap().path = outside_path.to_string_lossy().into_owned();
        store.write_meta_atomic(&meta).await.unwrap();

        let data = Bytes::from_static(b"hello");
        let stream: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data) }));
        store.write(id, 0, stream).await.unwrap();

        assert_eq!(
            fs::read(&outside_path).await.unwrap().as_slice(),
            b"outside"
        );
        assert_eq!(
            fs::read(store.data_path(id)).await.unwrap().as_slice(),
            b"hello"
        );

        let meta = store.read_meta(id).await.unwrap();
        assert_eq!(
            meta.storage.unwrap().path,
            store.data_path(id).to_string_lossy().into_owned()
        );
    }

    #[tokio::test]
    async fn test_disk_store_remove_ignores_tampered_storage_path() {
        let (store, _temp_dir) = create_test_store();
        let outside_dir = TempDir::new().unwrap();
        let outside_path = outside_dir.path().join("outside.bin");
        fs::write(&outside_path, b"outside").await.unwrap();

        let id = "test-tamper-remove";
        store.create(create_test_upload_info(id)).await.unwrap();

        let mut meta = store.read_meta(id).await.unwrap();
        meta.storage.as_mut().unwrap().path = outside_path.to_string_lossy().into_owned();
        store.write_meta_atomic(&meta).await.unwrap();

        store.remove(id).await.unwrap();

        assert_eq!(
            fs::read(&outside_path).await.unwrap().as_slice(),
            b"outside"
        );
        assert!(!store.data_path(id).exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn metadata_replace_failure_preserves_existing_upload() {
        use std::os::windows::fs::OpenOptionsExt;

        let (store, _directory) = create_test_store();
        let id = "preserve-metadata";
        store.create(create_test_upload_info(id)).await.unwrap();
        let mut metadata = store.read_meta(id).await.unwrap();
        let original = fs::read(store.meta_path(id)).await.unwrap();
        let temporary = store.meta_tmp_path(id);
        fs::write(&temporary, b"").await.unwrap();
        // Permit writing the temporary file, but prevent renaming it while
        // this handle is open. The destination must survive a failed replace.
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0x1 | 0x2)
            .open(&temporary)
            .unwrap();
        metadata.offset = 1;
        assert!(store.write_meta_atomic(&metadata).await.is_err());
        drop(handle);
        assert_eq!(fs::read(store.meta_path(id)).await.unwrap(), original);
    }

    #[tokio::test]
    async fn test_disk_store_get_upload_file_info_not_found() {
        let (store, _temp_dir) = create_test_store();

        let result = store.get_upload_file_info("non-existent").await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TusError::NotFound));
    }

    #[tokio::test]
    async fn test_disk_store_declare_upload_length() {
        let (store, _temp_dir) = create_test_store();
        let upload_info = UploadInfo {
            id: "test-declare".to_owned(),
            size: None,
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        store.create(upload_info).await.unwrap();

        store
            .declare_upload_length("test-declare", 2048)
            .await
            .unwrap();

        let info = store.get_upload_file_info("test-declare").await.unwrap();
        assert_eq!(info.size, Some(2048));
    }

    #[tokio::test]
    async fn test_disk_store_declare_upload_length_too_small() {
        let (store, _temp_dir) = create_test_store();
        let upload_info = UploadInfo {
            id: "test-declare-small".to_owned(),
            size: None,
            offset: Some(100), // Already has some offset
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        store.create(upload_info).await.unwrap();

        // Try to declare length smaller than current offset
        let result = store.declare_upload_length("test-declare-small", 50).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TusError::PayloadTooLarge));
    }

    #[tokio::test]
    async fn test_disk_store_write() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, _temp_dir) = create_test_store();
        let upload_info = UploadInfo {
            id: "test-write".to_owned(),
            size: Some(100),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        store.create(upload_info).await.unwrap();

        let data = Bytes::from("Hello, World!");
        let stream: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data) }));

        let written = store.write("test-write", 0, stream).await.unwrap();
        assert_eq!(written, 13);

        let info = store.get_upload_file_info("test-write").await.unwrap();
        assert_eq!(info.offset, Some(13));
    }

    #[tokio::test]
    async fn interrupted_write_preserves_committed_prefix() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, _directory) = create_test_store();
        let id = "interrupted-write";
        let mut upload = create_test_upload_info(id);
        upload.size = None;
        store.create(upload).await.unwrap();
        store
            .write(
                id,
                0,
                Box::pin(stream::iter([Ok(Bytes::from_static(b"prefix"))])),
            )
            .await
            .unwrap();
        let result = store
            .write(
                id,
                6,
                Box::pin(stream::iter([
                    Ok(Bytes::from_static(b"old tail")),
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "interrupted")),
                ])),
            )
            .await;
        assert!(matches!(result, Err(TusError::Internal(_))));
        assert_eq!(store.read_meta(id).await.unwrap().offset, 6);
        assert_eq!(fs::read(store.data_path(id)).await.unwrap(), b"prefix");
    }

    #[tokio::test]
    async fn retry_discards_uncommitted_tail_before_completing() {
        use bytes::Bytes;
        use futures_util::stream;

        for suffix in ["", "abc"] {
            let (store, _directory) = create_test_store();
            let id = "retry-old-tail";
            let mut upload = create_test_upload_info(id);
            upload.size = None;
            store.create(upload).await.unwrap();
            store
                .write(
                    id,
                    0,
                    Box::pin(stream::iter([Ok(Bytes::from_static(b"prefix"))])),
                )
                .await
                .unwrap();
            // Simulate data left beyond the committed offset by an older
            // failed write. Even an empty completion must remove that tail.
            fs::write(store.data_path(id), b"prefix old uncommitted tail")
                .await
                .unwrap();
            store
                .declare_upload_length(id, 6 + suffix.len() as u64)
                .await
                .unwrap();
            store
                .write(
                    id,
                    6,
                    Box::pin(stream::iter([Ok(Bytes::copy_from_slice(
                        suffix.as_bytes(),
                    ))])),
                )
                .await
                .unwrap();
            assert_eq!(
                fs::read(store.data_path(id)).await.unwrap(),
                format!("prefix{suffix}").as_bytes()
            );
            let info = store.get_upload_file_info(id).await.unwrap();
            assert_eq!(info.offset, info.size);
        }
    }

    #[tokio::test]
    async fn test_disk_store_write_offset_mismatch() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, _temp_dir) = create_test_store();
        let upload_info = create_test_upload_info("test-write-mismatch");

        store.create(upload_info).await.unwrap();

        let data = Bytes::from("test");
        let stream: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data) }));

        // Try to write at wrong offset
        let result = store.write("test-write-mismatch", 100, stream).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            TusError::OffsetMismatch { expected, got } => {
                assert_eq!(expected, 0);
                assert_eq!(got, 100);
            }
            _ => panic!("Expected OffsetMismatch error"),
        }
    }

    #[tokio::test]
    async fn test_disk_store_write_payload_too_large() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, _temp_dir) = create_test_store();
        let upload_info = UploadInfo {
            id: "test-write-large".to_owned(),
            size: Some(5), // Only 5 bytes allowed
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        store.create(upload_info).await.unwrap();

        let data = Bytes::from("This is too long");
        let stream: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data) }));

        let result = store.write("test-write-large", 0, stream).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TusError::PayloadTooLarge));
    }

    #[tokio::test]
    async fn test_disk_store_write_limited_payload_too_large_deferred_size() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, _temp_dir) = create_test_store();
        let upload_info = UploadInfo {
            id: "test-write-limited".to_owned(),
            size: None,
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        store.create(upload_info).await.unwrap();

        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from_static(b"12345")),
            Ok(Bytes::from_static(b"6")),
        ];
        let stream: ByteStream = Box::pin(stream::iter(chunks));

        let result = store
            .write_limited("test-write-limited", 0, stream, Some(5))
            .await;
        assert!(matches!(result, Err(TusError::PayloadTooLarge)));

        let info = store
            .get_upload_file_info("test-write-limited")
            .await
            .unwrap();
        assert_eq!(info.offset, Some(0));

        let meta = store.read_meta("test-write-limited").await.unwrap();
        let data_path = store.resolve_data_path("test-write-limited", meta.storage.as_ref());
        let data_len = fs::metadata(data_path).await.unwrap().len();
        assert_eq!(data_len, 0);
    }

    #[tokio::test]
    async fn test_disk_store_write_not_found() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, _temp_dir) = create_test_store();

        let data = Bytes::from("test");
        let stream: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data) }));

        let result = store.write("non-existent", 0, stream).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TusError::NotFound));
    }

    #[tokio::test]
    async fn test_disk_store_write_multiple_chunks() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, _temp_dir) = create_test_store();
        let upload_info = UploadInfo {
            id: "test-multi-chunk".to_owned(),
            size: Some(100),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        store.create(upload_info).await.unwrap();

        // First write
        let data1 = Bytes::from("Hello, ");
        let stream1: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data1) }));
        let written1 = store.write("test-multi-chunk", 0, stream1).await.unwrap();
        assert_eq!(written1, 7);

        // Second write
        let data2 = Bytes::from("World!");
        let stream2: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data2) }));
        let written2 = store.write("test-multi-chunk", 7, stream2).await.unwrap();
        assert_eq!(written2, 6);

        let info = store
            .get_upload_file_info("test-multi-chunk")
            .await
            .unwrap();
        assert_eq!(info.offset, Some(13));
    }

    #[tokio::test]
    async fn finalization_second_commit_failure_preserves_completed_record() {
        let (store, directory) = create_test_store();
        let id = "completed-record";
        let mut upload = create_test_upload_info(id);
        upload.size = Some(5);
        upload.metadata = Some(Metadata(HashMap::from([(
            "filename".into(),
            Some(b"completed.txt".to_vec()),
        )])));
        store.create(upload).await.unwrap();
        let mut meta = store.read_meta(id).await.unwrap();
        fs::write(store.data_path(id), b"hello").await.unwrap();
        meta.offset = 5;
        store.write_meta_atomic(&meta).await.unwrap();

        fs::create_dir(store.meta_tmp_path(id)).await.unwrap();
        store.try_finalize_if_complete(&mut meta).await;
        let recorded = store.get_upload_file_info(id).await.unwrap();
        assert_eq!(recorded.offset, Some(5));
        assert_eq!(
            recorded.storage.unwrap().path,
            store.data_path(id).to_string_lossy()
        );
        assert_eq!(fs::read(store.data_path(id)).await.unwrap(), b"hello");
        assert!(!directory.path().join("data/completed.txt").exists());
        assert_eq!(
            meta.storage.unwrap().path,
            store.data_path(id).to_string_lossy()
        );
        fs::remove_dir(store.meta_tmp_path(id)).await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_finalization_states_remain_readable_and_idempotent() {
        use salvo_core::Service;
        use salvo_core::http::StatusCode;
        use salvo_core::test::{ResponseExt, TestClient};

        use crate::Tus;

        // Reconstruct the on-disk states at cancellation boundaries. Unlike
        // timing a task abort, this deterministically covers partial fallback
        // copies and metadata committed before source cleanup on every platform.
        for phase in 0..4 {
            let (store, directory) = create_test_store();
            let id = "interrupted-finalization";
            let mut upload = create_test_upload_info(id);
            upload.size = Some(5);
            upload.metadata = Some(Metadata(HashMap::from([(
                "filename".into(),
                Some(b"completed.txt".to_vec()),
            )])));
            store.create(upload).await.unwrap();
            fs::write(store.data_path(id), b"hello").await.unwrap();
            let mut meta = store.read_meta(id).await.unwrap();
            meta.offset = 5;
            store.write_meta_atomic(&meta).await.unwrap();
            let destination = directory.path().join("data/completed.txt");
            match phase {
                // Progress committed, no destination yet.
                0 => {}
                1 => fs::write(&destination, b"he").await.unwrap(), // Copy cancelled.
                2 | 3 => {
                    assert!(
                        DiskStore::copy_file_no_replace(&store.data_path(id), &destination)
                            .await
                            .unwrap()
                    );
                    if phase == 3 {
                        meta.storage.as_mut().unwrap().path =
                            destination.to_string_lossy().into_owned();
                        store.write_meta_atomic(&meta).await.unwrap();
                    }
                }
                _ => unreachable!(),
            }
            // Reopen from disk: recovery does not depend on process-local state.
            let reopened = DiskStore::new().disk_root(directory.path());
            let service = Service::new(
                Tus::new()
                    .path("/uploads")
                    .store(reopened.clone())
                    .into_router(),
            );
            let url = format!("http://localhost/uploads/{id}");
            let head = TestClient::head(&url)
                .add_header("tus-resumable", "1.0.0", true)
                .send(&service)
                .await;
            assert_eq!(head.status_code, Some(StatusCode::OK));
            assert_eq!(head.headers()["upload-offset"], "5");
            let mut get = TestClient::get(&url)
                .add_header("tus-resumable", "1.0.0", true)
                .send(&service)
                .await;
            assert_eq!(get.status_code, Some(StatusCode::OK));
            assert_eq!(get.take_bytes(None).await.unwrap(), "hello");
            let replay = TestClient::patch(&url)
                .add_header("tus-resumable", "1.0.0", true)
                .add_header("content-type", "application/offset+octet-stream", true)
                .add_header("upload-offset", "0", true)
                .body("hello")
                .send(&service)
                .await;
            assert_eq!(replay.status_code, Some(StatusCode::CONFLICT));
            let mut final_path = None;
            for _ in 0..2 {
                let retry = TestClient::patch(&url)
                    .add_header("tus-resumable", "1.0.0", true)
                    .add_header("content-type", "application/offset+octet-stream", true)
                    .add_header("upload-offset", "5", true)
                    .body("")
                    .send(&service)
                    .await;
                assert_eq!(retry.status_code, Some(StatusCode::NO_CONTENT));
                assert_eq!(retry.headers()["upload-offset"], "5");
                let info = reopened.get_upload_file_info(id).await.unwrap();
                let path = info.storage.unwrap().path;
                assert_eq!(fs::read(&path).await.unwrap(), b"hello");
                if let Some(previous) = &final_path {
                    assert_eq!(&path, previous);
                }
                final_path = Some(path);
            }
            let deleted = TestClient::delete(&url)
                .add_header("tus-resumable", "1.0.0", true)
                .send(&service)
                .await;
            assert_eq!(deleted.status_code, Some(StatusCode::NO_CONTENT));
            assert!(!Path::new(&final_path.unwrap()).exists());
            let head = TestClient::head(&url)
                .add_header("tus-resumable", "1.0.0", true)
                .send(&service)
                .await;
            assert_eq!(head.status_code, Some(StatusCode::NOT_FOUND));
            let get = TestClient::get(&url)
                .add_header("tus-resumable", "1.0.0", true)
                .send(&service)
                .await;
            assert_eq!(get.status_code, Some(StatusCode::NOT_FOUND));
        }
    }
    #[tokio::test]
    async fn finalization_metadata_failure_keeps_upload_retryable() {
        use bytes::Bytes;
        use futures_util::stream;
        let (store, _directory) = create_test_store();
        let id = "finalization-retry";
        let mut upload = create_test_upload_info(id);
        upload.size = Some(5);
        upload.metadata = Some(Metadata(HashMap::from([(
            "filename".into(),
            Some(b"completed.txt".to_vec()),
        )])));
        store.create(upload).await.unwrap();
        // Deterministic metadata write failure on Windows and Unix.
        fs::create_dir(store.meta_tmp_path(id)).await.unwrap();
        assert!(
            store
                .write(
                    id,
                    0,
                    Box::pin(stream::iter([Ok(Bytes::from_static(b"hello"))]))
                )
                .await
                .is_err()
        );
        fs::remove_dir(store.meta_tmp_path(id)).await.unwrap();
        let info = store.get_upload_file_info(id).await.unwrap();
        assert_eq!(info.offset, Some(0));
        assert!(Path::new(&info.storage.unwrap().path).exists());
        assert_eq!(
            store
                .write(
                    id,
                    0,
                    Box::pin(stream::iter([Ok(Bytes::from_static(b"hello"))]))
                )
                .await
                .unwrap(),
            5
        );
        let info = store.get_upload_file_info(id).await.unwrap();
        assert_eq!(info.offset, Some(5));
        assert_eq!(
            fs::read(info.storage.unwrap().path).await.unwrap(),
            b"hello"
        );
    }

    #[tokio::test]
    async fn zero_length_create_finalization_failure_does_not_publish_payload() {
        let (store, directory) = create_test_store();
        let id = "empty-finalization";
        store.ensure_root().await.unwrap();
        let mut upload = create_test_upload_info(id);
        upload.size = Some(0);
        upload.metadata = Some(Metadata(HashMap::from([(
            "filename".into(),
            Some(b"empty.txt".to_vec()),
        )])));
        fs::create_dir(store.meta_tmp_path(id)).await.unwrap();
        assert!(store.create(upload.clone()).await.is_err());
        assert!(!directory.path().join("data/empty.txt").exists());
        fs::remove_dir(store.meta_tmp_path(id)).await.unwrap();
        let created = store.create(upload).await.unwrap();
        assert!(Path::new(&created.storage.unwrap().path).exists());
    }
    #[tokio::test]
    async fn test_disk_store_finalize_on_complete() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, temp_dir) = create_test_store();

        let mut metadata = HashMap::new();
        metadata.insert(
            "filename".to_owned(),
            Some("myfile.txt".as_bytes().to_vec()),
        );

        let upload_info = UploadInfo {
            id: "test-finalize".to_owned(),
            size: Some(5),
            offset: Some(0),
            metadata: Some(Metadata(metadata)),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        store.create(upload_info).await.unwrap();

        let data = Bytes::from("hello");
        let stream: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data) }));
        store.write("test-finalize", 0, stream).await.unwrap();

        // Check that the file was renamed
        let info = store.get_upload_file_info("test-finalize").await.unwrap();
        assert!(info.storage.is_some());
        let storage = info.storage.unwrap();
        assert!(storage.path.contains("myfile.txt"));

        // Verify file exists at final path
        assert!(temp_dir.path().join("data/myfile.txt").exists());
    }

    #[tokio::test]
    async fn test_disk_store_finalize_uses_fallback_without_overwriting_existing_file() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, temp_dir) = create_test_store();
        store.ensure_root().await.unwrap();
        fs::write(temp_dir.path().join("data/myfile.txt"), b"existing")
            .await
            .unwrap();

        let mut metadata = HashMap::new();
        metadata.insert(
            "filename".to_owned(),
            Some("myfile.txt".as_bytes().to_vec()),
        );
        let id = "test-finalize-fallback";
        let upload_info = UploadInfo {
            id: id.to_owned(),
            size: Some(5),
            offset: Some(0),
            metadata: Some(Metadata(metadata)),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        store.create(upload_info).await.unwrap();

        let data = Bytes::from("hello");
        let stream: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data) }));
        store.write(id, 0, stream).await.unwrap();

        assert_eq!(
            fs::read(temp_dir.path().join("data/myfile.txt"))
                .await
                .unwrap()
                .as_slice(),
            b"existing"
        );
        assert_eq!(
            fs::read(
                temp_dir
                    .path()
                    .join("data/myfile-test-finalize-fallback.txt")
            )
            .await
            .unwrap()
            .as_slice(),
            b"hello"
        );

        let info = store.get_upload_file_info(id).await.unwrap();
        assert!(
            info.storage
                .unwrap()
                .path
                .contains("myfile-test-finalize-fallback.txt")
        );
    }

    #[tokio::test]
    async fn test_disk_store_finalize_keeps_internal_path_when_targets_exist() {
        use bytes::Bytes;
        use futures_util::stream;

        let (store, temp_dir) = create_test_store();
        store.ensure_root().await.unwrap();
        fs::write(temp_dir.path().join("data/myfile.txt"), b"existing-primary")
            .await
            .unwrap();
        fs::write(
            temp_dir
                .path()
                .join("data/myfile-test-finalize-collision.txt"),
            b"existing-fallback",
        )
        .await
        .unwrap();

        let mut metadata = HashMap::new();
        metadata.insert(
            "filename".to_owned(),
            Some("myfile.txt".as_bytes().to_vec()),
        );
        let id = "test-finalize-collision";
        let upload_info = UploadInfo {
            id: id.to_owned(),
            size: Some(5),
            offset: Some(0),
            metadata: Some(Metadata(metadata)),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };
        store.create(upload_info).await.unwrap();

        let data = Bytes::from("hello");
        let stream: ByteStream =
            Box::pin(stream::once(async move { Ok::<_, std::io::Error>(data) }));
        store.write(id, 0, stream).await.unwrap();

        assert_eq!(
            fs::read(temp_dir.path().join("data/myfile.txt"))
                .await
                .unwrap()
                .as_slice(),
            b"existing-primary"
        );
        assert_eq!(
            fs::read(
                temp_dir
                    .path()
                    .join("data/myfile-test-finalize-collision.txt")
            )
            .await
            .unwrap()
            .as_slice(),
            b"existing-fallback"
        );
        assert_eq!(
            fs::read(store.data_path(id)).await.unwrap().as_slice(),
            b"hello"
        );

        let info = store.get_upload_file_info(id).await.unwrap();
        assert_eq!(
            info.storage.unwrap().path,
            store.data_path(id).to_string_lossy().into_owned()
        );
    }

    #[tokio::test]
    async fn test_copy_file_no_replace_retains_source_without_overwriting() {
        let (_store, temp_dir) = create_test_store();
        let source = temp_dir.path().join("source.bin");
        let target = temp_dir.path().join("target.bin");

        fs::write(&source, b"new").await.unwrap();
        assert!(
            DiskStore::copy_file_no_replace(&source, &target)
                .await
                .unwrap()
        );
        assert!(source.exists());
        assert_eq!(fs::read(&target).await.unwrap().as_slice(), b"new");

        let second_source = temp_dir.path().join("second-source.bin");
        fs::write(&second_source, b"second").await.unwrap();
        assert!(
            !DiskStore::copy_file_no_replace(&second_source, &target)
                .await
                .unwrap()
        );
        assert!(second_source.exists());
        assert_eq!(fs::read(&target).await.unwrap().as_slice(), b"new");
    }

    #[tokio::test]
    async fn test_disk_store_create_with_metadata() {
        let (store, _temp_dir) = create_test_store();

        let mut metadata = HashMap::new();
        metadata.insert("filename".to_owned(), Some("test.pdf".as_bytes().to_vec()));
        metadata.insert(
            "filetype".to_owned(),
            Some("application/pdf".as_bytes().to_vec()),
        );

        let upload_info = UploadInfo {
            id: "test-metadata".to_owned(),
            size: Some(1024),
            offset: Some(0),
            metadata: Some(Metadata(metadata)),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        store.create(upload_info).await.unwrap();

        let info = store.get_upload_file_info("test-metadata").await.unwrap();
        assert!(info.metadata.is_some());
        let meta = info.metadata.unwrap();
        assert_eq!(meta.get("filename"), Some(&Some(b"test.pdf".to_vec())));
    }

    #[test]
    fn test_metadata_value_extraction() {
        let meta = MetaUpload {
            id: "test".to_owned(),
            size: Some(100),
            offset: 0,
            metadata: Some({
                let mut m = HashMap::new();
                m.insert("key1".to_owned(), Some("value1".as_bytes().to_vec()));
                m.insert("key2".to_owned(), None);
                m
            }),
            storage: None,
            creation_date: "2024-01-01".to_owned(),
        };

        assert_eq!(
            DiskStore::metadata_value(&meta, "key1"),
            Some("value1".to_owned())
        );
        assert_eq!(DiskStore::metadata_value(&meta, "key2"), None);
        assert_eq!(DiskStore::metadata_value(&meta, "key3"), None);
    }

    #[test]
    fn test_disk_store_clone() {
        let store1 = DiskStore::new().disk_root("/path1");
        let store2 = store1.clone();
        assert_eq!(store1.root, store2.root);
    }

    #[tokio::test]
    async fn test_disk_store_expiration_and_delete_expired() {
        use std::time::Duration;

        let (_unused, temp_dir) = create_test_store();
        let store = DiskStore::new()
            .disk_root(temp_dir.path())
            .expiration(Duration::from_secs(3600));

        assert!(store.has_extension(Extension::Expiration));
        assert_eq!(store.get_expiration(), Some(Duration::from_secs(3600)));
        assert_eq!(
            DiskStore::new().expiration(Duration::ZERO).get_expiration(),
            None
        );
        let locker = crate::MemoryLocker::new();
        // Empty root before creation returns 0 cleanly.
        assert_eq!(store.delete_expired(&locker).await.unwrap(), 0);

        let now = chrono::Utc::now();
        let expired_unfinished = UploadInfo {
            id: "expired-unfinished".to_owned(),
            size: Some(100),
            offset: Some(10),
            metadata: None,
            storage: None,
            creation_date: (now - chrono::Duration::hours(2)).to_rfc3339(),
        };
        let active_unfinished = UploadInfo {
            id: "active-unfinished".to_owned(),
            size: Some(100),
            offset: Some(10),
            metadata: None,
            storage: None,
            creation_date: (now - chrono::Duration::minutes(10)).to_rfc3339(),
        };
        let old_completed = UploadInfo {
            id: "old-completed".to_owned(),
            size: Some(0),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: (now - chrono::Duration::hours(5)).to_rfc3339(),
        };

        store.create(expired_unfinished).await.unwrap();
        store.create(active_unfinished).await.unwrap();
        store.create(old_completed).await.unwrap();

        let deleted = store.delete_expired(&locker).await.unwrap();
        assert_eq!(deleted, 1);

        assert!(matches!(
            store.get_upload_file_info("expired-unfinished").await,
            Err(TusError::NotFound)
        ));
        assert!(
            store
                .get_upload_file_info("active-unfinished")
                .await
                .is_ok()
        );
        assert!(store.get_upload_file_info("old-completed").await.is_ok());

        // An in-flight write holding the upload write lock that finishes the upload
        // after crossing the expiration deadline must not be deleted by `Tus::delete_expired()`.
        use bytes::Bytes;
        use futures_util::stream;

        let locker = crate::MemoryLocker::new();
        let tus = crate::Tus::new()
            .locker(locker.clone())
            .store(store.clone());

        let in_flight = UploadInfo {
            id: "completing-under-lock".to_owned(),
            size: Some(4),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: (now - chrono::Duration::hours(2)).to_rfc3339(),
        };
        store.create(in_flight).await.unwrap();

        let write_guard = crate::Locker::write_lock(&locker, "completing-under-lock")
            .await
            .unwrap();
        let sweep_task = tokio::spawn({
            let tus = tus.clone();
            async move { tus.delete_expired().await.unwrap() }
        });
        tokio::task::yield_now().await;

        store
            .write(
                "completing-under-lock",
                0,
                Box::pin(stream::iter([Ok(Bytes::from_static(b"done"))])),
            )
            .await
            .unwrap();
        drop(write_guard);

        assert_eq!(sweep_task.await.unwrap(), 0);
        let preserved = store
            .get_upload_file_info("completing-under-lock")
            .await
            .unwrap();
        assert_eq!(preserved.offset, Some(4));
    }

    #[tokio::test]
    async fn test_disk_store_max_uploads_enforces_cap_and_sweeps_expired_before_rejecting() {
        use std::time::Duration;

        let (_unused, temp_dir) = create_test_store();
        let store = DiskStore::new()
            .disk_root(temp_dir.path())
            .expiration(Duration::from_secs(3600))
            .max_uploads(2);

        let now = chrono::Utc::now();
        let expired = UploadInfo {
            id: "slot-expired".to_owned(),
            size: Some(64),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: (now - chrono::Duration::hours(3)).to_rfc3339(),
        };
        let fresh1 = UploadInfo {
            id: "slot-fresh-1".to_owned(),
            size: Some(64),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: now.to_rfc3339(),
        };
        let fresh2 = UploadInfo {
            id: "slot-fresh-2".to_owned(),
            size: Some(64),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: now.to_rfc3339(),
        };
        let overflow = UploadInfo {
            id: "slot-overflow".to_owned(),
            size: Some(64),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: now.to_rfc3339(),
        };

        let locker = crate::MemoryLocker::new();
        store.create(expired).await.unwrap();
        store.create(fresh1).await.unwrap();

        // Direct `DataStore::create` without a `Locker` never unlinks expired files unlocked.
        assert!(matches!(
            store.create(fresh2.clone()).await,
            Err(TusError::PayloadTooLarge)
        ));
        assert!(store.get_upload_file_info("slot-expired").await.is_ok());

        // With `Locker` protection, creating `fresh2` safely sweeps `slot-expired` and succeeds!
        store.create_with_locker(fresh2, &locker).await.unwrap();
        assert!(matches!(
            store.get_upload_file_info("slot-expired").await,
            Err(TusError::NotFound)
        ));

        // Now 2 active non-expired uploads exist (`slot-fresh-1`, `slot-fresh-2`), so `overflow`
        // is rejected with `TusError::PayloadTooLarge` and leaves no orphaned data file behind.
        assert!(matches!(
            store.create_with_locker(overflow.clone(), &locker).await,
            Err(TusError::PayloadTooLarge)
        ));
        assert!(!store.data_path("slot-overflow").exists());

        // Removing one upload frees a slot so `overflow` can now be created.
        store.remove("slot-fresh-1").await.unwrap();
        store.create(overflow).await.unwrap();
    }

    #[tokio::test]
    async fn post_at_max_uploads_never_unlinks_locked_expired_upload_and_recovers_after_release() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use bytes::Bytes;
        use futures_util::stream;
        use salvo_core::http::StatusCode;
        use salvo_core::prelude::Service;
        use salvo_core::test::TestClient;

        #[derive(Clone, Default)]
        struct TryMemoryLocker {
            held: Arc<Mutex<HashSet<String>>>,
        }
        #[async_trait]
        impl crate::Locker for TryMemoryLocker {
            async fn lock(&self, id: &str) -> TusResult<crate::LockGuard> {
                let mut held = self.held.lock().unwrap();
                if !held.insert(id.to_owned()) {
                    return Err(TusError::LockTimeout);
                }
                struct Release {
                    held: Arc<Mutex<HashSet<String>>>,
                    id: String,
                }
                impl Drop for Release {
                    fn drop(&mut self) {
                        self.held.lock().unwrap().remove(&self.id);
                    }
                }
                Ok(crate::LockGuard::new(Release {
                    held: Arc::clone(&self.held),
                    id: id.to_owned(),
                }))
            }
        }

        let (_unused, temp_dir) = create_test_store();
        let store = DiskStore::new()
            .disk_root(temp_dir.path())
            .expiration(Duration::from_millis(40))
            .max_uploads(1);
        let locker = TryMemoryLocker::default();
        let tus = crate::Tus::new()
            .path("/files")
            .locker(locker.clone())
            .store(store.clone());
        let service = Service::new(tus.into_router());

        // Create `"active-upload"` and write partial data while holding its write lock past
        // expiration.
        store
            .create(UploadInfo {
                id: "active-upload".to_owned(),
                size: Some(8),
                offset: Some(0),
                metadata: None,
                storage: None,
                creation_date: chrono::Utc::now().to_rfc3339(),
            })
            .await
            .unwrap();
        let active_guard = crate::Locker::write_lock(&locker, "active-upload")
            .await
            .unwrap();
        store
            .write(
                "active-upload",
                0,
                Box::pin(stream::iter([Ok(Bytes::from_static(b"part"))])),
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;

        // Concurrent `POST` while `"active-upload"` holds `write_lock` MUST fail with `413`
        // without unlinking `"active-upload"`'s payload or metadata!
        let blocked_post = TestClient::post("http://localhost/files")
            .add_header("tus-resumable", crate::TUS_VERSION, true)
            .add_header("upload-length", "16", true)
            .send(&service)
            .await;
        assert_eq!(
            blocked_post.status_code,
            Some(StatusCode::PAYLOAD_TOO_LARGE)
        );

        let info = store.get_upload_file_info("active-upload").await.unwrap();
        assert_eq!(info.offset, Some(4));
        assert_eq!(
            fs::read(store.data_path("active-upload")).await.unwrap(),
            b"part"
        );

        // Once `"active-upload"` releases its lock (still unfinished & expired), a subsequent
        // `POST` safely sweeps it under `Locker` and succeeds with `201 Created`!
        drop(active_guard);

        let ok_post = TestClient::post("http://localhost/files")
            .add_header("tus-resumable", crate::TUS_VERSION, true)
            .add_header("upload-length", "16", true)
            .send(&service)
            .await;
        assert_eq!(ok_post.status_code, Some(StatusCode::CREATED));
        assert!(matches!(
            store.get_upload_file_info("active-upload").await,
            Err(TusError::NotFound)
        ));
    }
}
