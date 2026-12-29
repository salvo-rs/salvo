use std::path::Path;
use std::sync::Arc;

use futures_util::{StreamExt, stream};
use salvo_core::fs::NamedFile;
use salvo_core::http::body::BytesFrame;
use salvo_core::http::header::{
    CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use salvo_core::http::{HeaderValue, Method, StatusCode};
use salvo_core::{Depot, Request, Response, Router, handler};

use crate::error::{ProtocolError, TusError};
use crate::handlers::{Metadata, apply_common_headers, upload_expiration};
use crate::method_override::TusMethodFilter;
use crate::stores::ByteStream;
use crate::utils::{check_tus_version, sanitize_path_component};
use crate::{CancellationContext, H_TUS_RESUMABLE, H_TUS_VERSION, TUS_VERSION, Tus};

fn extract_safe_download_filename(metadata: Option<&Metadata>) -> Option<String> {
    let raw = metadata?.get_text("filename").ok().flatten()?.trim();
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(|c| c.is_ascii_control()) {
        return None;
    }
    // Strip both Unix `/` and Windows `\` directory prefixes regardless of host OS.
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let file_name = Path::new(base).file_name()?.to_string_lossy();
    sanitize_path_component(&file_name).map(str::to_owned)
}

fn build_attachment_disposition_header(filename: Option<&str>) -> HeaderValue {
    let Some(filename) = filename else {
        return HeaderValue::from_static("attachment");
    };
    let mut ascii_fallback = String::with_capacity(filename.len());
    let mut needs_rfc5987 = false;
    for ch in filename.chars() {
        match ch {
            '"' | '\\' => {
                ascii_fallback.push('_');
                needs_rfc5987 = true;
            }
            c if c.is_ascii_control() || !c.is_ascii() => {
                ascii_fallback.push('_');
                needs_rfc5987 = true;
            }
            c => ascii_fallback.push(c),
        }
    }
    let formatted = if needs_rfc5987 {
        use std::fmt::Write as _;
        let mut encoded = String::with_capacity(filename.len() * 3);
        for &b in filename.as_bytes() {
            if b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'&'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
            {
                encoded.push(b as char);
            } else {
                let _ = write!(encoded, "%{b:02X}");
            }
        }
        format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
    } else {
        format!("attachment; filename=\"{ascii_fallback}\"")
    };
    HeaderValue::from_str(&formatted).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

fn cap_stream_to_offset(stream: ByteStream, max_offset: u64) -> ByteStream {
    Box::pin(stream::unfold(
        (stream, max_offset),
        |(mut stream, remaining)| async move {
            if remaining == 0 {
                return None;
            }
            match stream.next().await {
                None => None,
                Some(Ok(mut chunk)) => {
                    if chunk.len() as u64 > remaining {
                        chunk.truncate(remaining as usize);
                    }
                    let next_remaining = remaining - chunk.len() as u64;
                    Some((Ok(chunk), (stream, next_remaining)))
                }
                Some(Err(err)) => Some((Err(err), (stream, 0))),
            }
        },
    ))
}

#[handler]
async fn get(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let state = depot.get_typed::<Arc<Tus>>().expect("missing tus state");
    let opts = &state.options;
    if !opts.enable_download {
        res.status_code(StatusCode::METHOD_NOT_ALLOWED);
        return;
    }
    let store = &state.store;
    let had_content_disposition = res.headers.contains_key(CONTENT_DISPOSITION);
    let headers = apply_common_headers(req, opts, &mut res.headers);

    if let Err(e) = check_tus_version(
        req.headers()
            .get(H_TUS_RESUMABLE)
            .and_then(|v| v.to_str().ok()),
    ) {
        if matches!(e, ProtocolError::UnsupportedTusVersion(_)) {
            headers.insert(H_TUS_VERSION, HeaderValue::from_static(TUS_VERSION));
        }
        res.status_code(TusError::Protocol(e).status());
        return;
    }

    let id = match opts.extract_file_id_from_request(req) {
        Ok(id) => id,
        Err(e) => {
            res.status_code(e.status());
            return;
        }
    };

    if let Some(on_incoming_request) = &opts.on_incoming_request {
        on_incoming_request(req, id.clone()).await;
    }

    // Opening and constructing the representation must happen under the same
    // lock as reading its committed offset. Otherwise completion or DELETE can
    // move/remove the path between the metadata lookup and open.
    let lock = match opts
        .acquire_read_lock(req, &id, CancellationContext::new())
        .await
    {
        Ok(lock) => lock,
        Err(e) => {
            res.status_code = Some(e.status());
            return;
        }
    };

    let info = match store.get_upload_file_info(&id).await {
        Ok(info) => info,
        Err(e) => {
            res.status_code(e.status());
            return;
        }
    };

    if upload_expiration(store.as_ref(), &info).is_some_and(|expires| chrono::Utc::now() > expires)
    {
        res.status_code = Some(TusError::FileNoLongerExists.status());
        return;
    }
    let Some(offset) = info.offset else {
        res.status_code = Some(TusError::Internal("upload offset missing".into()).status());
        return;
    };

    let safe_filename = extract_safe_download_filename(info.metadata.as_ref());

    if let Some(storage) = info.storage.as_ref().filter(|s| s.type_name == "file") {
        let mut builder = NamedFile::builder(&storage.path)
            .max_length(offset)
            .use_content_type_options(true);
        if had_content_disposition {
            builder.disable_content_disposition();
        } else if let Some(ref name) = safe_filename {
            builder = builder.attached_name(name.clone());
        } else {
            builder = builder.disposition_type("attachment");
        }
        let Ok(file) = builder.build().await else {
            res.status_code = Some(TusError::Internal("upload data unavailable".into()).status());
            return;
        };
        file.send(req.headers(), res).await;
        res.headers
            .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        if !had_content_disposition && !res.headers.contains_key(CONTENT_DISPOSITION) {
            res.headers.insert(
                CONTENT_DISPOSITION,
                build_attachment_disposition_header(safe_filename.as_deref()),
            );
        }
        if res.body.is_stream() {
            // Streaming outlives the handler. Keep the shared lock until EOF or
            // response cancellation, so a writer cannot truncate this snapshot and
            // DELETE/finalization cannot replace its backing file while it is read.
            let body = res.take_body();
            res.stream(stream::unfold(
                (body, lock),
                |(mut body, lock)| async move {
                    body.next()
                        .await
                        .map(|frame| (frame.map(BytesFrame), (body, lock)))
                },
            ));
        }
        return;
    }

    let reader = match store.get_reader(&id).await {
        Ok(Some(reader)) => reader,
        Ok(None) => {
            let reason = match info.storage {
                Some(storage) => format!("unsupported storage type: {}", storage.type_name),
                None => "upload storage info missing".to_owned(),
            };
            res.status_code = Some(TusError::Internal(reason).status());
            return;
        }
        Err(e) => {
            res.status_code = Some(e.status());
            return;
        }
    };

    res.status_code(StatusCode::OK);
    res.headers
        .insert(CONTENT_LENGTH, HeaderValue::from(offset));
    res.headers
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if !res.headers.contains_key(CONTENT_TYPE) {
        res.headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
    }
    if !had_content_disposition {
        res.headers.insert(
            CONTENT_DISPOSITION,
            build_attachment_disposition_header(safe_filename.as_deref()),
        );
    }

    let capped = cap_stream_to_offset(reader, offset);
    res.stream(stream::unfold(
        (capped, lock),
        |(mut stream, lock)| async move {
            stream
                .next()
                .await
                .map(|chunk| (chunk.map(BytesFrame::data), (stream, lock)))
        },
    ));
}

pub(crate) fn get_handler() -> Router {
    Router::with_path("{id}")
        .filter(TusMethodFilter(Method::GET))
        .goal(get)
}
