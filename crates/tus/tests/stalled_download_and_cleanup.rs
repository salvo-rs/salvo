//! Integration tests for the stalled-download idle watchdog on `GET /{id}` and
//! periodic expired-upload background cleanup tasks (`spawn_cleanup_task`).
#![allow(missing_docs, clippy::unwrap_used)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use salvo_core::http::StatusCode;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_tus::options::TusOptions;
use salvo_tus::{
    ByteStream, DataStore, DiskStore, Extension, Locker, MemoryLocker, Metadata, StoreInfo, Tus,
    TusError, TusResult, UploadInfo,
};

async fn seed_disk_upload(
    store: &DiskStore,
    id: &str,
    prefix: Bytes,
    total_size: u64,
    filename: Option<&[u8]>,
) {
    let metadata = filename.map(|name| {
        Metadata(HashMap::from([(
            "filename".to_owned(),
            Some(name.to_vec()),
        )]))
    });
    store
        .create(UploadInfo {
            id: id.to_owned(),
            size: Some(total_size),
            offset: Some(0),
            metadata,
            storage: None,
            creation_date: chrono::Utc::now().to_rfc3339(),
        })
        .await
        .unwrap();
    if !prefix.is_empty() {
        store
            .write(id, 0, Box::pin(stream::iter([Ok(prefix)])))
            .await
            .unwrap();
    }
}

#[test]
fn download_idle_timeout_defaults_and_builders() {
    let default_tus = Tus::new();
    assert_eq!(
        default_tus.options().download_idle_timeout,
        Some(Duration::from_secs(60))
    );

    let custom = Tus::new().with_download_idle_timeout(Duration::from_millis(250));
    assert_eq!(
        custom.options().download_idle_timeout,
        Some(Duration::from_millis(250))
    );

    let zero_disabled = Tus::new().with_download_idle_timeout(Duration::ZERO);
    assert_eq!(zero_disabled.options().download_idle_timeout, None);

    let explicit_disabled = Tus::new().without_download_idle_timeout();
    assert_eq!(explicit_disabled.options().download_idle_timeout, None);

    let opts = TusOptions::default()
        .with_download_idle_timeout(Duration::from_secs(5))
        .without_download_idle_timeout();
    assert_eq!(opts.download_idle_timeout, None);
}

#[tokio::test]
async fn stalled_disk_download_after_one_chunk_releases_file_and_lock_for_delete() {
    let directory = tempfile::tempdir().unwrap();
    let store = DiskStore::new().disk_root(directory.path());
    // 2 MiB exceeds NamedFile's 1 MiB preload threshold and yields two 1 MiB chunks.
    let payload = Bytes::from(vec![b'a'; 2 * 1024 * 1024]);
    seed_disk_upload(&store, "stalled-del", payload, 3 * 1024 * 1024, None).await;

    let service = Service::new(
        Tus::new()
            .path("/uploads")
            .store(store)
            .with_download_idle_timeout(Duration::from_millis(80))
            .into_router(),
    );
    let url = "http://localhost/uploads/stalled-del";

    let mut download = TestClient::get(url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(download.status_code, Some(StatusCode::OK));
    assert!(download.body.is_stream());

    // Read the first chunk, then stall and stop polling `download.body`.
    let first_frame = download
        .body
        .next()
        .await
        .expect("expected first chunk")
        .expect("first chunk should succeed");
    let first_data = first_frame.into_data().expect("expected data frame");
    assert_eq!(first_data.len(), 1024 * 1024);

    // Concurrent DELETE must initially wait on the active download's read_lock,
    // then complete promptly once the 80ms watchdog closes the file handle and
    // drops the read_lock (including on Windows where open handles block unlink).
    let deletion = TestClient::delete(url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service);
    tokio::pin!(deletion);
    std::future::poll_fn(|cx| {
        assert!(deletion.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;

    let deleted = tokio::time::timeout(Duration::from_secs(3), deletion)
        .await
        .expect("stalled download watchdog did not unblock DELETE in time");
    assert_eq!(deleted.status_code, Some(StatusCode::NO_CONTENT));
    assert!(!directory.path().join("data/stalled-del.bin").exists());

    // Polling the timed-out download afterwards must yield a timeout error once, then EOF.
    let err = download
        .body
        .next()
        .await
        .expect("expected timeout error item")
        .expect_err("stalled stream must error after idle timeout");
    assert!(
        err.to_string().contains("tus download stream idle timeout"),
        "unexpected timeout error: {err}"
    );
    assert!(download.body.next().await.is_none());
}

#[tokio::test]
async fn stalled_unpolled_disk_download_unblocks_completing_patch_and_errors_on_late_read() {
    let directory = tempfile::tempdir().unwrap();
    let store = DiskStore::new().disk_root(directory.path());
    let prefix = Bytes::from(vec![b'p'; 2 * 1024 * 1024]);
    let offset = prefix.len();
    seed_disk_upload(
        &store,
        "stalled-patch",
        prefix,
        (offset + 6) as u64,
        Some(b"finalized.dat"),
    )
    .await;

    let service = Service::new(
        Tus::new()
            .path("/uploads")
            .store(store)
            .with_download_idle_timeout(Duration::from_millis(80))
            .into_router(),
    );
    let url = "http://localhost/uploads/stalled-patch";

    // Caller fetches response headers and never polls the body at all.
    let mut stalled_download = TestClient::get(url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(stalled_download.status_code, Some(StatusCode::OK));
    assert!(stalled_download.body.is_stream());

    // Concurrent completing PATCH writes final bytes and finalizes/renames the file.
    let patch = TestClient::patch(url)
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .add_header("upload-offset", offset.to_string(), true)
        .body("suffix")
        .send(&service);
    tokio::pin!(patch);
    std::future::poll_fn(|cx| {
        assert!(patch.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;

    let completed = tokio::time::timeout(Duration::from_secs(3), patch)
        .await
        .expect("stalled download watchdog did not unblock PATCH in time");
    assert_eq!(completed.status_code, Some(StatusCode::NO_CONTENT));
    assert!(directory.path().join("data/finalized.dat").exists());
    assert!(!directory.path().join("data/stalled-patch.bin").exists());

    // Reading the stalled body now fails with idle timeout instead of reading unlocked data.
    let read_err = stalled_download
        .take_bytes(None)
        .await
        .expect_err("expected late read on stalled download to fail");
    assert!(
        read_err
            .to_string()
            .contains("tus download stream idle timeout"),
        "unexpected error: {read_err}"
    );
}

#[derive(Default)]
struct SlowChunkStore {
    records: Mutex<HashMap<String, (UploadInfo, Vec<Bytes>)>>,
    hang_after_first_chunk: bool,
}

#[async_trait]
impl DataStore for SlowChunkStore {
    fn extensions(&self) -> HashSet<Extension> {
        HashSet::from([Extension::Creation, Extension::Termination])
    }

    async fn create(&self, mut file: UploadInfo) -> TusResult<UploadInfo> {
        file.storage = Some(StoreInfo {
            type_name: "custom".to_owned(),
            path: format!("custom://{}", file.id),
            bucket: None,
        });
        self.records
            .lock()
            .unwrap()
            .insert(file.id.clone(), (file.clone(), Vec::new()));
        Ok(file)
    }

    async fn remove(&self, id: &str) -> TusResult<()> {
        self.records
            .lock()
            .unwrap()
            .remove(id)
            .map(|_| ())
            .ok_or(TusError::NotFound)
    }

    async fn write(&self, id: &str, offset: u64, mut stream: ByteStream) -> TusResult<u64> {
        let mut chunks = Vec::new();
        let mut total = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| TusError::Internal(e.to_string()))?;
            total += chunk.len() as u64;
            chunks.push(chunk);
        }
        let mut guard = self.records.lock().unwrap();
        let (info, stored) = guard.get_mut(id).ok_or(TusError::NotFound)?;
        if info.offset != Some(offset) {
            return Err(TusError::InvalidOffset);
        }
        stored.extend(chunks);
        info.offset = Some(offset + total);
        Ok(total)
    }

    async fn get_reader(&self, id: &str) -> TusResult<Option<ByteStream>> {
        let chunks = self
            .records
            .lock()
            .unwrap()
            .get(id)
            .map(|(_, chunks)| chunks.clone())
            .ok_or(TusError::NotFound)?;
        if self.hang_after_first_chunk {
            let first = chunks.into_iter().next().unwrap_or_default();
            Ok(Some(Box::pin(
                stream::iter([Ok(first)]).chain(stream::pending()),
            )))
        } else {
            Ok(Some(Box::pin(stream::iter(chunks.into_iter().map(Ok)))))
        }
    }

    async fn get_upload_file_info(&self, id: &str) -> TusResult<UploadInfo> {
        self.records
            .lock()
            .unwrap()
            .get(id)
            .map(|(info, _)| info.clone())
            .ok_or(TusError::NotFound)
    }

    async fn declare_upload_length(&self, id: &str, length: u64) -> TusResult<()> {
        let mut guard = self.records.lock().unwrap();
        let (info, _) = guard.get_mut(id).ok_or(TusError::NotFound)?;
        info.size = Some(length);
        Ok(())
    }

    async fn delete_expired(&self, _locker: &dyn Locker) -> TusResult<u32> {
        Ok(0)
    }
}

#[tokio::test]
async fn custom_reader_watchdog_releases_lock_and_wakes_pending_poll_on_idle_timeout() {
    let store = Arc::new(SlowChunkStore {
        records: Mutex::new(HashMap::new()),
        hang_after_first_chunk: true,
    });
    store
        .create(UploadInfo {
            id: "custom-stalled".to_owned(),
            size: Some(12),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: chrono::Utc::now().to_rfc3339(),
        })
        .await
        .unwrap();
    store
        .write(
            "custom-stalled",
            0,
            Box::pin(stream::iter([
                Ok(Bytes::from_static(b"chunk1")),
                Ok(Bytes::from_static(b"chunk2")),
            ])),
        )
        .await
        .unwrap();

    #[derive(Clone)]
    struct SharedStore(Arc<SlowChunkStore>);

    #[async_trait]
    impl DataStore for SharedStore {
        fn extensions(&self) -> HashSet<Extension> {
            self.0.extensions()
        }
        async fn create(&self, file: UploadInfo) -> TusResult<UploadInfo> {
            self.0.create(file).await
        }
        async fn remove(&self, id: &str) -> TusResult<()> {
            self.0.remove(id).await
        }
        async fn write(&self, id: &str, offset: u64, stream: ByteStream) -> TusResult<u64> {
            self.0.write(id, offset, stream).await
        }
        async fn get_reader(&self, id: &str) -> TusResult<Option<ByteStream>> {
            self.0.get_reader(id).await
        }
        async fn get_upload_file_info(&self, id: &str) -> TusResult<UploadInfo> {
            self.0.get_upload_file_info(id).await
        }
        async fn declare_upload_length(&self, id: &str, length: u64) -> TusResult<()> {
            self.0.declare_upload_length(id, length).await
        }
        async fn delete_expired(&self, locker: &dyn Locker) -> TusResult<u32> {
            self.0.delete_expired(locker).await
        }
    }

    let service = Service::new(
        Tus::new()
            .path("/uploads")
            .store(SharedStore(Arc::clone(&store)))
            .with_download_idle_timeout(Duration::from_millis(80))
            .into_router(),
    );
    let url = "http://localhost/uploads/custom-stalled";

    let mut download = TestClient::get(url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(download.status_code, Some(StatusCode::OK));

    // Actively awaiting `take_bytes` hits `Poll::Pending` after chunk 1; the watchdog
    // must wake the stored waker after 80ms, fail the stream, and unblock DELETE.
    let read_fut = async move { download.take_bytes(None).await };
    let delete_fut = TestClient::delete(url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service);

    let (read_res, delete_res) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(read_fut, delete_fut)
    })
    .await
    .expect("custom reader watchdog timed out");
    let err = read_res.expect_err("expected idle timeout error from stalled custom reader");
    assert!(
        err.to_string().contains("tus download stream idle timeout"),
        "unexpected error: {err}"
    );
    assert_eq!(delete_res.status_code, Some(StatusCode::NO_CONTENT));
}

#[tokio::test]
async fn active_download_polling_within_idle_window_completes_intact_past_single_timeout() {
    let store = SlowChunkStore {
        records: Mutex::new(HashMap::new()),
        hang_after_first_chunk: false,
    };
    let expected_chunks: Vec<Bytes> = (0..6u8)
        .map(|i| Bytes::from(vec![b'0' + i; 4096]))
        .collect();
    let total_len: u64 = expected_chunks.iter().map(|c| c.len() as u64).sum();
    store
        .create(UploadInfo {
            id: "active-dl".to_owned(),
            size: Some(total_len),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: chrono::Utc::now().to_rfc3339(),
        })
        .await
        .unwrap();
    store
        .write(
            "active-dl",
            0,
            Box::pin(stream::iter(expected_chunks.clone().into_iter().map(Ok))),
        )
        .await
        .unwrap();

    // Idle timeout is 120ms; we will poll 6 chunks spaced 30ms apart (~150ms total > 120ms),
    // staying well within the 120ms idle window on each poll.
    let service = Service::new(
        Tus::new()
            .path("/uploads")
            .store(store)
            .with_download_idle_timeout(Duration::from_millis(120))
            .into_router(),
    );
    let url = "http://localhost/uploads/active-dl";

    let mut download = TestClient::get(url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(download.status_code, Some(StatusCode::OK));

    let mut collected = Vec::with_capacity(total_len as usize);
    while let Some(frame) = download.body.next().await {
        let frame = frame.expect("active download chunk should not time out");
        if let Ok(data) = frame.into_data() {
            collected.extend_from_slice(&data);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let expected: Vec<u8> = expected_chunks
        .into_iter()
        .flat_map(|b| b.to_vec())
        .collect();
    assert_eq!(collected, expected);

    // Also verify DiskStore multi-megabyte active download completes intact.
    let directory = tempfile::tempdir().unwrap();
    let disk_store = DiskStore::new().disk_root(directory.path());
    let disk_payload = Bytes::from(
        (0..2_500_000usize)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>(),
    );
    seed_disk_upload(
        &disk_store,
        "active-disk",
        disk_payload.clone(),
        disk_payload.len() as u64,
        None,
    )
    .await;
    let disk_service = Service::new(
        Tus::new()
            .path("/uploads")
            .store(disk_store)
            .with_download_idle_timeout(Duration::from_millis(200))
            .into_router(),
    );
    let mut disk_dl = TestClient::get("http://localhost/uploads/active-disk")
        .add_header("tus-resumable", "1.0.0", true)
        .send(&disk_service)
        .await;
    assert_eq!(disk_dl.status_code, Some(StatusCode::OK));
    assert_eq!(disk_dl.take_bytes(None).await.unwrap(), disk_payload);
    // Also verify `without_download_idle_timeout()` keeps a paused download alive.
    let no_timeout_service = Service::new(
        Tus::new()
            .path("/uploads")
            .store(DiskStore::new().disk_root(directory.path()))
            .without_download_idle_timeout()
            .into_router(),
    );
    let mut paused_dl = TestClient::get("http://localhost/uploads/active-disk")
        .add_header("tus-resumable", "1.0.0", true)
        .send(&no_timeout_service)
        .await;
    assert_eq!(paused_dl.status_code, Some(StatusCode::OK));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(paused_dl.take_bytes(None).await.unwrap(), disk_payload);
}

#[tokio::test]
async fn spawn_cleanup_task_purges_expired_unfinished_uploads_under_lock_and_keeps_valid_ones() {
    let directory = tempfile::tempdir().unwrap();
    let store = DiskStore::new()
        .disk_root(directory.path())
        .expiration(Duration::from_secs(2));
    let locker = MemoryLocker::new();
    let tus = Tus::new()
        .path("/uploads")
        .store(store.clone())
        .locker(locker.clone());

    let past = (chrono::Utc::now() - chrono::Duration::seconds(30)).to_rfc3339();
    let now = chrono::Utc::now().to_rfc3339();

    // 1. Expired unfinished upload -> should be deleted automatically.
    store
        .create(UploadInfo {
            id: "expired-unfinished".to_owned(),
            size: Some(100),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: past.clone(),
        })
        .await
        .unwrap();
    store
        .write(
            "expired-unfinished",
            0,
            Box::pin(stream::iter([Ok(Bytes::from_static(b"partial"))])),
        )
        .await
        .unwrap();

    // 2. Completed upload older than the expiration window -> must NOT be deleted.
    store
        .create(UploadInfo {
            id: "completed-old".to_owned(),
            size: Some(4),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: past.clone(),
        })
        .await
        .unwrap();
    store
        .write(
            "completed-old",
            0,
            Box::pin(stream::iter([Ok(Bytes::from_static(b"done"))])),
        )
        .await
        .unwrap();

    // 3. Non-expired unfinished upload -> must NOT be deleted.
    store
        .create(UploadInfo {
            id: "fresh-unfinished".to_owned(),
            size: Some(100),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: now,
        })
        .await
        .unwrap();

    let cleanup_handle = tus.spawn_cleanup_task(Duration::from_millis(25));

    // Wait for `expired-unfinished` to be swept.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                store.get_upload_file_info("expired-unfinished").await,
                Err(TusError::NotFound)
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expired-unfinished was not purged by Tus::spawn_cleanup_task");

    // 4. Verify locker coordination: an expired unfinished upload whose lock is currently held must
    //    NOT be removed until the lock is released.
    let held_guard = locker.read_lock("locked-expired").await.unwrap();
    store
        .create(UploadInfo {
            id: "locked-expired".to_owned(),
            size: Some(100),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: past,
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(90)).await;
    assert!(
        store.get_upload_file_info("locked-expired").await.is_ok(),
        "cleanup task removed an upload while its lock was held"
    );

    // Release the lock; the cleanup task should now finish sweeping `locked-expired`.
    drop(held_guard);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                store.get_upload_file_info("locked-expired").await,
                Err(TusError::NotFound)
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("locked-expired was not purged after lock release");

    // Completed and non-expired uploads must remain intact.
    let completed = store.get_upload_file_info("completed-old").await.unwrap();
    assert_eq!(completed.offset, Some(4));
    let fresh = store
        .get_upload_file_info("fresh-unfinished")
        .await
        .unwrap();
    assert_eq!(fresh.offset, Some(0));

    cleanup_handle.abort();
    let _ = cleanup_handle.await;

    // Also verify `DiskStore::spawn_cleanup_task` directly and `Duration::ZERO` clamping
    // (must never panic on zero interval).
    store
        .create(UploadInfo {
            id: "disk-zero-interval".to_owned(),
            size: Some(50),
            offset: Some(0),
            metadata: None,
            storage: None,
            creation_date: (chrono::Utc::now() - chrono::Duration::seconds(30)).to_rfc3339(),
        })
        .await
        .unwrap();

    let locker_arc: Arc<dyn Locker> = Arc::new(locker);
    let disk_cleanup = store.spawn_cleanup_task(locker_arc, Duration::ZERO);
    let tus_zero_cleanup = tus.spawn_cleanup_task(Duration::ZERO);

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                store.get_upload_file_info("disk-zero-interval").await,
                Err(TusError::NotFound)
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("DiskStore::spawn_cleanup_task(Duration::ZERO) did not purge expired upload");

    disk_cleanup.abort();
    tus_zero_cleanup.abort();
    let _ = disk_cleanup.await;
    let _ = tus_zero_cleanup.await;

    // Completed and fresh uploads are still untouched after all sweeps.
    assert!(store.get_upload_file_info("completed-old").await.is_ok());
    assert!(store.get_upload_file_info("fresh-unfinished").await.is_ok());
}
