//! Integration tests for TUS 1.0.0 `checksum` extension, `GET /{id}` security
//! hardening, `enable_download(false)`, and custom `DataStore::get_reader` support.
#![allow(missing_docs, clippy::unwrap_used)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use salvo_core::http::{HeaderValue, StatusCode};
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_tus::{
    ByteStream, ChecksumAlgorithm, DataStore, DiskStore, Extension, H_TUS_CHECKSUM_ALGORITHM,
    H_TUS_EXTENSION, H_UPLOAD_CHECKSUM, StoreInfo, Tus, TusError, TusResult, UploadInfo,
};

fn checksum_header(alg: ChecksumAlgorithm, data: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(alg.compute(data));
    format!("{} {b64}", alg.as_str())
}

#[tokio::test]
async fn options_advertises_checksum_extension_and_algorithms() {
    let directory = tempfile::tempdir().unwrap();
    let service = Service::new(
        Tus::new()
            .path("/uploads")
            .storage_root(directory.path())
            .into_router(),
    );

    let res = TestClient::options("http://localhost/uploads")
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::NO_CONTENT));

    let ext = res.headers()[H_TUS_EXTENSION].to_str().unwrap();
    assert!(
        ext.split(',').any(|token| token == "checksum"),
        "Tus-Extension missing checksum: {ext}"
    );
    assert_eq!(
        res.headers()[H_TUS_CHECKSUM_ALGORITHM].to_str().unwrap(),
        "sha256,sha1,crc32"
    );
    let allow_headers = res.headers()["access-control-allow-headers"]
        .to_str()
        .unwrap();
    assert!(allow_headers.contains("Upload-Checksum"));
    let expose_headers = res.headers()["access-control-expose-headers"]
        .to_str()
        .unwrap();
    assert!(expose_headers.contains("Tus-Checksum-Algorithm"));
}

#[tokio::test]
async fn patch_and_post_verify_sha256_sha1_and_crc32_and_rollback_on_460_mismatch() {
    let status_460 = StatusCode::from_u16(460).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let service = Service::new(
        Tus::new()
            .path("/uploads")
            .storage_root(directory.path())
            .into_router(),
    );

    // 1. Multi-chunk upload testing all three algorithms + rollback on 460 Checksum Mismatch.
    let created = TestClient::post("http://localhost/uploads")
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("upload-length", "15", true)
        .send(&service)
        .await;
    assert_eq!(created.status_code, Some(StatusCode::CREATED));
    let url = format!(
        "http://localhost{}",
        created.headers()["location"].to_str().unwrap()
    );

    // Chunk 1 ("hello") with sha256
    let p1 = TestClient::patch(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .add_header("upload-offset", "0", true)
        .add_header(
            H_UPLOAD_CHECKSUM,
            checksum_header(ChecksumAlgorithm::Sha256, b"hello"),
            true,
        )
        .body("hello")
        .send(&service)
        .await;
    assert_eq!(p1.status_code, Some(StatusCode::NO_CONTENT));
    assert_eq!(p1.headers()["upload-offset"], "5");

    // Malformed / unsupported Upload-Checksum returns 400 Bad Request without advancing offset.
    for invalid in [
        "md5 1B2M2Y8AsgTpgAmY7PhCfg==",
        "sha256 !!!not-base64!!!",
        "sha256",
        "sha256 aGVsbG8= extra",
    ] {
        let bad = TestClient::patch(&url)
            .add_header("tus-resumable", "1.0.0", true)
            .add_header("content-type", "application/offset+octet-stream", true)
            .add_header("upload-offset", "5", true)
            .add_header(H_UPLOAD_CHECKSUM, invalid, true)
            .body("-tus-")
            .send(&service)
            .await;
        assert_eq!(bad.status_code, Some(StatusCode::BAD_REQUEST), "{invalid}");
    }

    // Corrupted Chunk 2 ("CORRUPT" sent with checksum for "-tus-") -> 460 Checksum Mismatch!
    let mismatch = TestClient::patch(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .add_header("upload-offset", "5", true)
        .add_header(
            H_UPLOAD_CHECKSUM,
            checksum_header(ChecksumAlgorithm::Sha1, b"-tus-"),
            true,
        )
        .body("CORRUPT")
        .send(&service)
        .await;
    assert_eq!(mismatch.status_code, Some(status_460));

    // Stored offset MUST remain 5 (and uncommitted bytes truncated back to 5).
    let head = TestClient::head(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(head.headers()["upload-offset"], "5");

    // Retry Chunk 2 ("-tus-") from original Upload-Offset: 5 with sha1 -> succeeds!
    let p2 = TestClient::patch(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .add_header("upload-offset", "5", true)
        .add_header(
            H_UPLOAD_CHECKSUM,
            checksum_header(ChecksumAlgorithm::Sha1, b"-tus-"),
            true,
        )
        .body("-tus-")
        .send(&service)
        .await;
    assert_eq!(p2.status_code, Some(StatusCode::NO_CONTENT));
    assert_eq!(p2.headers()["upload-offset"], "10");

    // Chunk 3 ("world") with crc32 -> completes upload!
    let p3 = TestClient::patch(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .add_header("upload-offset", "10", true)
        .add_header(
            H_UPLOAD_CHECKSUM,
            checksum_header(ChecksumAlgorithm::Crc32, b"world"),
            true,
        )
        .body("world")
        .send(&service)
        .await;
    assert_eq!(p3.status_code, Some(StatusCode::NO_CONTENT));
    assert_eq!(p3.headers()["upload-offset"], "15");

    let mut dl = TestClient::get(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(dl.status_code, Some(StatusCode::OK));
    assert_eq!(dl.take_string().await.unwrap(), "hello-tus-world");

    // 2. POST creation-with-upload checksum mismatch returns 460 and removes rejected upload.
    let bad_post = TestClient::post("http://localhost/uploads")
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("upload-length", "4", true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .add_header(
            H_UPLOAD_CHECKSUM,
            checksum_header(ChecksumAlgorithm::Sha256, b"good"),
            true,
        )
        .body("evil")
        .send(&service)
        .await;
    assert_eq!(bad_post.status_code, Some(status_460));
    assert!(!bad_post.headers().contains_key("location"));

    // Valid POST creation-with-upload with crc32 succeeds.
    let good_post = TestClient::post("http://localhost/uploads")
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("upload-length", "4", true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .add_header(
            H_UPLOAD_CHECKSUM,
            checksum_header(ChecksumAlgorithm::Crc32, b"good"),
            true,
        )
        .body("good")
        .send(&service)
        .await;
    assert_eq!(good_post.status_code, Some(StatusCode::CREATED));
    assert_eq!(good_post.headers()["upload-offset"], "4");
}

#[tokio::test]
async fn enable_download_false_disables_get_endpoint_and_updates_options() {
    let directory = tempfile::tempdir().unwrap();
    let service = Service::new(
        Tus::new()
            .path("/uploads")
            .storage_root(directory.path())
            .enable_download(false)
            .into_router(),
    );

    let opts_res = TestClient::options("http://localhost/uploads")
        .send(&service)
        .await;
    assert_eq!(opts_res.status_code, Some(StatusCode::NO_CONTENT));
    let allow_methods = opts_res.headers()["access-control-allow-methods"]
        .to_str()
        .unwrap();
    assert!(
        !allow_methods.contains("GET"),
        "allow_methods={allow_methods}"
    );

    let created = TestClient::post("http://localhost/uploads")
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("upload-length", "4", true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .body("data")
        .send(&service)
        .await;
    assert_eq!(created.status_code, Some(StatusCode::CREATED));
    let url = format!(
        "http://localhost{}",
        created.headers()["location"].to_str().unwrap()
    );

    // HEAD still works when downloads are disabled.
    let head = TestClient::head(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(head.status_code, Some(StatusCode::OK));

    // Direct GET and X-HTTP-Method-Override: GET both return 405 Method Not Allowed.
    let get_res = TestClient::get(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(get_res.status_code, Some(StatusCode::METHOD_NOT_ALLOWED));

    let override_get = TestClient::post(&url)
        .add_header("x-http-method-override", "GET", true)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(
        override_get.status_code,
        Some(StatusCode::METHOD_NOT_ALLOWED)
    );
}

#[derive(Default)]
struct InMemoryStore {
    records: Mutex<HashMap<String, (UploadInfo, Vec<u8>)>>,
}

#[async_trait]
impl DataStore for InMemoryStore {
    fn extensions(&self) -> HashSet<Extension> {
        HashSet::from([
            Extension::Creation,
            Extension::CreationWithUpload,
            Extension::Termination,
            Extension::Checksum,
        ])
    }

    async fn create(&self, mut file: UploadInfo) -> TusResult<UploadInfo> {
        file.storage = Some(StoreInfo {
            type_name: "memory".to_owned(),
            path: format!("mem://{}", file.id),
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
        let mut staged = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| TusError::Internal(e.to_string()))?;
            staged.extend_from_slice(&chunk);
        }
        let mut guard = self.records.lock().unwrap();
        let (info, data) = guard.get_mut(id).ok_or(TusError::NotFound)?;
        if info.offset != Some(offset) {
            return Err(TusError::InvalidOffset);
        }
        let written = staged.len() as u64;
        data.extend_from_slice(&staged);
        info.offset = Some(offset + written);
        Ok(written)
    }

    async fn get_reader(&self, id: &str) -> TusResult<Option<ByteStream>> {
        let guard = self.records.lock().unwrap();
        let (_, data) = guard.get(id).ok_or(TusError::NotFound)?;
        let snapshot = Bytes::from(data.clone());
        Ok(Some(Box::pin(stream::once(async move { Ok(snapshot) }))))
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

    async fn delete_expired(&self, _locker: &dyn salvo_tus::Locker) -> TusResult<u32> {
        Ok(0)
    }
}

#[handler]
async fn preset_custom_disposition(req: &mut Request, res: &mut Response) {
    if req.headers().contains_key("x-preset-disposition") {
        res.headers_mut().insert(
            "content-disposition",
            HeaderValue::from_static("attachment; filename=\"override.bin\""),
        );
    }
}

#[tokio::test]
async fn custom_datastore_streams_downloads_with_hardened_headers_and_respects_preset_disposition()
{
    let service = Service::new(
        Router::with_hoop(preset_custom_disposition).push(
            Tus::new()
                .path("/uploads")
                .store(InMemoryStore::default())
                .into_router(),
        ),
    );

    let svg_payload = "<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"alert(1)\"/>";
    let meta_filename = base64::engine::general_purpose::STANDARD.encode("../../evil.svg");
    let created = TestClient::post("http://localhost/uploads")
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("upload-length", svg_payload.len().to_string(), true)
        .add_header("upload-metadata", format!("filename {meta_filename}"), true)
        .add_header("content-type", "application/offset+octet-stream", true)
        .add_header(
            H_UPLOAD_CHECKSUM,
            checksum_header(ChecksumAlgorithm::Sha256, svg_payload.as_bytes()),
            true,
        )
        .body(svg_payload)
        .send(&service)
        .await;
    assert_eq!(created.status_code, Some(StatusCode::CREATED));
    let url = format!(
        "http://localhost{}",
        created.headers()["location"].to_str().unwrap()
    );

    // Custom memory store serves GET /{id} via `get_reader` with `nosniff` and sanitized filename!
    let mut dl = TestClient::get(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .send(&service)
        .await;
    assert_eq!(dl.status_code, Some(StatusCode::OK));
    assert_eq!(dl.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        dl.headers()["content-disposition"],
        "attachment; filename=\"evil.svg\""
    );
    assert_eq!(dl.headers()["content-type"], "application/octet-stream");
    assert_eq!(dl.take_string().await.unwrap(), svg_payload);

    // Pre-existing Content-Disposition set by outer middleware is preserved, while nosniff remains
    // enforced.
    let mut dl_preset = TestClient::get(&url)
        .add_header("tus-resumable", "1.0.0", true)
        .add_header("x-preset-disposition", "1", true)
        .send(&service)
        .await;
    assert_eq!(dl_preset.status_code, Some(StatusCode::OK));
    assert_eq!(dl_preset.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        dl_preset.headers()["content-disposition"],
        "attachment; filename=\"override.bin\""
    );
    assert_eq!(dl_preset.take_string().await.unwrap(), svg_payload);

    // Also verify `DiskStore::get_reader` directly reads only committed bytes.
    let dir = tempfile::tempdir().unwrap();
    let disk = Arc::new(DiskStore::new().disk_root(dir.path()));
    disk.create(UploadInfo {
        id: "direct-reader".into(),
        size: Some(10),
        offset: Some(0),
        metadata: None,
        storage: None,
        creation_date: "2026-12-29T00:00:00Z".into(),
    })
    .await
    .unwrap();
    disk.write(
        "direct-reader",
        0,
        Box::pin(stream::iter([Ok(Bytes::from_static(b"abcdef"))])),
    )
    .await
    .unwrap();
    let mut reader = disk.get_reader("direct-reader").await.unwrap().unwrap();
    let mut out = Vec::new();
    while let Some(chunk) = reader.next().await {
        out.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(out, b"abcdef");
}
