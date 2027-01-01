use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::StreamExt;
use salvo_core::http::{HeaderValue, Method, StatusCode};
use salvo_core::{Depot, Request, Response, Router, handler};

use crate::checksum::{UploadChecksum, wrap_checksum_stream};
use crate::error::{ProtocolError, TusError};
use crate::handlers::{Metadata, apply_common_headers, finish_upload, upload_expiration};
use crate::method_override::TusMethodFilter;
use crate::stores::{ByteStream, Extension, UploadInfo};
use crate::utils::{check_tus_version, is_safe_upload_id, parse_u64, validate_header};
use crate::{
    CT_OFFSET_OCTET_STREAM, CancellationContext, H_CONTENT_LENGTH, H_CONTENT_TYPE, H_TUS_RESUMABLE,
    H_TUS_VERSION, H_UPLOAD_CONCAT, H_UPLOAD_DEFER_LENGTH, H_UPLOAD_EXPIRES, H_UPLOAD_LENGTH,
    H_UPLOAD_METADATA, H_UPLOAD_OFFSET, TUS_VERSION, Tus,
};

/// HTTP/1.1 201 Created
/// Location: https://tus.example.org/files/24e533e02ec3bc40c387f1a0e460e216
/// Tus-Resumable: 1.0.0
#[handler]
async fn create(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<Tus>>().expect("missing tus state");
    let store = &state.store;
    let opts = &state.options;
    apply_common_headers(req, opts, &mut res.headers);
    if let Err(e) = check_tus_version(
        req.headers()
            .get(H_TUS_RESUMABLE)
            .and_then(|v| v.to_str().ok()),
    ) {
        if matches!(e, ProtocolError::UnsupportedTusVersion(_)) {
            res.headers
                .insert(H_TUS_VERSION, HeaderValue::from_static(TUS_VERSION));
        }
        res.status_code = Some(TusError::Protocol(e).status());
        return;
    }

    if req.headers().get(H_UPLOAD_CONCAT).is_some() {
        res.status_code =
            Some(TusError::Protocol(ProtocolError::UnsupportedConcatenationExtension).status());
        return;
    }

    let upload_length = req.headers().get(H_UPLOAD_LENGTH);
    let upload_defer_length = req.headers().get(H_UPLOAD_DEFER_LENGTH);
    let mut metadata_fields = req.headers().get_all(H_UPLOAD_METADATA).iter();
    let upload_metadata = metadata_fields.next();

    if upload_defer_length.is_some() && !store.has_extension(Extension::CreationDeferLength) {
        res.status_code = Some(
            TusError::Protocol(ProtocolError::UnsupportedCreationDeferLengthExtension).status(),
        );
        return;
    }

    if let Some(value) = upload_defer_length
        && !matches!(value.to_str(), Ok("1"))
    {
        res.status_code = Some(TusError::Protocol(ProtocolError::InvalidLength).status());
        return;
    }

    // Must provide either Upload-Length or Upload-Defer-Length, but not both or neither
    if upload_length.is_none() == upload_defer_length.is_none() {
        res.status_code = Some(TusError::Protocol(ProtocolError::InvalidLength).status());
        return;
    }

    let creation_with_upload = match req.headers().get(H_CONTENT_TYPE) {
        Some(value) if validate_header(CT_OFFSET_OCTET_STREAM, Some(value)) => true,
        Some(_) => {
            res.status_code = Some(TusError::Protocol(ProtocolError::InvalidContentType).status());
            return;
        }
        None => false,
    };
    if creation_with_upload && !store.has_extension(Extension::CreationWithUpload) {
        res.status_code = Some(
            TusError::Protocol(ProtocolError::UnsupportedCreationWithUploadExtension).status(),
        );
        return;
    }

    let upload_checksum = match UploadChecksum::parse_header(req.headers()) {
        Ok(checksum) => checksum,
        Err(e) => {
            res.status_code = Some(TusError::Protocol(e).status());
            return;
        }
    };
    if upload_checksum.is_some() {
        if !creation_with_upload {
            res.status_code = Some(TusError::Protocol(ProtocolError::InvalidChecksum).status());
            return;
        }
        if !store.has_extension(Extension::Checksum) {
            res.status_code =
                Some(TusError::Protocol(ProtocolError::UnsupportedChecksumExtension).status());
            return;
        }
    }

    // Retrieve and parse metadata
    let metadata = upload_metadata.map(|first| {
        let mut value =
            std::borrow::Cow::Borrowed(first.to_str().map_err(|_| ProtocolError::InvalidMetadata)?);
        // Treat repeated list fields as one value so duplicate-key checks
        // and the naming callback see every entry.
        for field in metadata_fields {
            if value.len().saturating_add(field.as_bytes().len())
                >= super::MAX_UPLOAD_METADATA_HEADER_LEN
            {
                return Err(ProtocolError::InvalidMetadata);
            }
            let joined = value.to_mut();
            joined.push(',');
            joined.push_str(field.to_str().map_err(|_| ProtocolError::InvalidMetadata)?);
        }
        Metadata::parse_metadata(&value)
    });
    let metadata = match metadata.transpose() {
        Ok(metadata) => metadata,
        Err(e) => {
            res.status_code = Some(TusError::Protocol(e).status());
            return;
        }
    };

    let upload_id = match (opts.upload_id_naming_function)(req, metadata.clone()).await {
        Ok(id) => id,
        Err(err) => {
            res.status_code = Some(err.status());
            return;
        }
    };
    if !is_safe_upload_id(&upload_id) {
        res.status_code = Some(TusError::FileIdError.status());
        return;
    }

    let upload_length_value = match upload_length {
        Some(value) => {
            if let Ok(v) = value.to_str() {
                match parse_u64(Some(v), H_UPLOAD_LENGTH) {
                    Ok(size) => Some(size),
                    Err(e) => {
                        res.status_code = Some(TusError::Protocol(e).status());
                        return;
                    }
                }
            } else {
                res.status_code =
                    Some(TusError::Protocol(ProtocolError::InvalidInt(H_UPLOAD_LENGTH)).status());
                return;
            }
        }
        None => None,
    };

    let max_file_size = opts
        .get_configured_max_size(req, Some(upload_id.clone()))
        .await;

    if let Some(size) = upload_length_value
        && max_file_size > 0
        && size > max_file_size
    {
        res.status_code = Some(TusError::Protocol(ProtocolError::ErrMaxSizeExceeded).status());
        return;
    }

    // Reject invalid creation requests before allocating persistent storage.
    let max_allowed = match (upload_length_value, max_file_size) {
        (Some(size), max) if max > 0 => Some(size.min(max)),
        (Some(size), _) => Some(size),
        (None, max) if max > 0 => Some(max),
        _ => None,
    };
    if creation_with_upload && let Some(value) = req.headers().get(H_CONTENT_LENGTH) {
        let Some(content_length) = value.to_str().ok().and_then(|v| v.parse::<u64>().ok()) else {
            res.status_code =
                Some(TusError::Protocol(ProtocolError::InvalidInt(H_CONTENT_LENGTH)).status());
            return;
        };
        if max_allowed.is_some_and(|limit| content_length > limit) {
            res.status_code = Some(TusError::Protocol(ProtocolError::ErrMaxSizeExceeded).status());
            return;
        }
    }

    if let Some(on_incoming_request) = &opts.on_incoming_request {
        on_incoming_request(req, upload_id.clone()).await;
    }

    let mut upload = UploadInfo {
        id: upload_id.clone(),
        size: upload_length_value,
        offset: Some(0),
        metadata,
        storage: None,
        creation_date: chrono::Utc::now().to_rfc3339(),
    };

    if let Some(on_upload_create) = &opts.on_upload_create {
        match on_upload_create(req, upload.clone()).await {
            Ok(patch) => {
                if let Some(metadata) = patch.metadata {
                    upload.metadata = Some(metadata);
                }
            }
            Err(e) => {
                res.status_code = Some(e.status());
                return;
            }
        }
    }

    let Ok(url) =
        opts.generate_upload_url_with_trusted_hops(req, &upload_id, state.trusted_proxy_hops)
    else {
        res.status_code = Some(TusError::GenerateUploadURLError.status());
        return;
    };
    let Ok(location) = HeaderValue::from_str(&url) else {
        res.status_code = Some(
            TusError::Internal("Generated upload URL is not a valid header value".into()).status(),
        );
        return;
    };

    res.status_code = Some(StatusCode::CREATED);

    let is_final = {
        let _lock = match opts
            .acquire_write_lock(req, &upload_id, CancellationContext::new())
            .await
        {
            Ok(lock) => lock,
            Err(e) => {
                res.status_code = Some(e.status());
                return;
            }
        };

        if let Err(e) = store.create(upload.clone()).await {
            let retry_err = if matches!(e, TusError::PayloadTooLarge)
                && store
                    .delete_expired(opts.locker.as_ref())
                    .await
                    .is_ok_and(|removed| removed > 0)
            {
                store.create(upload.clone()).await.err()
            } else {
                Some(e)
            };
            if let Some(err) = retry_err {
                res.status_code = Some(err.status());
                return;
            }
        }

        if creation_with_upload {
            let body = req.take_body();
            let checksum_mismatch = Arc::new(AtomicBool::new(false));
            let base_stream: ByteStream = Box::pin(
                body.map(|frame| frame.map(|frame| frame.into_data().unwrap_or_default())),
            );
            let stream: ByteStream = if let Some(checksum) = upload_checksum {
                wrap_checksum_stream(base_stream, checksum, checksum_mismatch.clone())
            } else {
                base_stream
            };
            let written = match store
                .write_limited(&upload_id, 0, stream, max_allowed)
                .await
            {
                Ok(written) => written,
                Err(e) => {
                    // No Location has been returned, so the client cannot resume or
                    // terminate this resource. Remove any partially written upload.
                    if let Err(cleanup_error) = store.remove(&upload_id).await {
                        tracing::warn!(id = %upload_id, error = %cleanup_error, "failed to remove rejected upload");
                    }
                    let status = if checksum_mismatch.load(Ordering::Relaxed) {
                        TusError::ChecksumMismatch.status()
                    } else {
                        e.status()
                    };
                    res.status_code = Some(status);
                    return;
                }
            };

            upload.offset = Some(written);
            res.headers
                .insert(H_UPLOAD_OFFSET, HeaderValue::from(written));
        }

        let is_final = upload.size == upload.offset;
        if is_final && opts.on_upload_finish.is_some() {
            // A store can assign or rename its storage path during creation and
            // writing. Read the final metadata while still holding the write lock.
            upload = match store.get_upload_file_info(&upload_id).await {
                Ok(upload) => upload,
                Err(error) => {
                    if let Err(cleanup_error) = store.remove(&upload_id).await {
                        tracing::warn!(id = %upload_id, error = %cleanup_error, "failed to remove upload after reading final metadata failed");
                    }
                    res.status_code = Some(error.status());
                    return;
                }
            };
        }
        is_final
    };

    tracing::info!("Generated file url: {}", &url);

    if let Some(expires) = upload_expiration(store.as_ref(), &upload) {
        let expires_value = expires.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        if let Ok(v) = HeaderValue::from_str(&expires_value) {
            res.headers.insert(H_UPLOAD_EXPIRES, v);
        }
    }
    if is_final && let Err(error) = finish_upload(req, res, opts, upload.clone()).await {
        res.status_code = Some(error.status());
        return;
    }

    // The Upload-Expires response header indicates the time after which the unfinished upload
    // expires. If expiration is known at creation time, Upload-Expires header MUST be included
    // in the response

    let should_set_location = matches!(res.status_code, Some(StatusCode::CREATED))
        || res.status_code.is_some_and(|s| s.is_redirection());
    if should_set_location {
        res.headers.insert("Location", location);
    }

    if res.body.is_none() {
        let status = res.status_code.unwrap_or(StatusCode::OK);
        if !status.is_client_error()
            && !status.is_server_error()
            && !status.is_redirection()
            && status != StatusCode::NO_CONTENT
            && status != StatusCode::SWITCHING_PROTOCOLS
        {
            res.render("");
        }
    }
}

pub(crate) fn post_handler() -> Router {
    Router::new()
        .filter(TusMethodFilter(Method::POST))
        .goal(create)
}
