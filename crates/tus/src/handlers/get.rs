use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use futures_util::{Stream, StreamExt, stream};
use salvo_core::fs::NamedFile;
use salvo_core::http::body::BytesFrame;
use salvo_core::http::header::{
    CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use salvo_core::http::{HeaderValue, Method, StatusCode};
use salvo_core::{Depot, Request, Response, Router, handler};

use crate::error::{ProtocolError, TusError};
use crate::handlers::{Metadata, apply_common_headers, upload_expiration};
use crate::lockers::LockGuard;
use crate::method_override::TusMethodFilter;
use crate::stores::ByteStream;
use crate::utils::{check_tus_version, sanitize_path_component};
use crate::{CancellationContext, H_TUS_RESUMABLE, H_TUS_VERSION, TUS_VERSION, Tus};

type FrameStream = Pin<Box<dyn Stream<Item = io::Result<BytesFrame>> + Send + 'static>>;

const DOWNLOAD_IDLE_TIMEOUT_MESSAGE: &str = "tus download stream idle timeout";

struct InnerDownloadState {
    stream: FrameStream,
    lock: LockGuard,
}

impl InnerDownloadState {
    fn close_ordered(self) {
        let Self { stream, lock } = self;
        // Close the underlying stream (including any open `NamedFile` /
        // `tokio::fs::File` handle) strictly before releasing the TUS `LockGuard`
        // so concurrent `DELETE` or `PATCH` requests on Windows never encounter
        // an open-file sharing violation upon acquiring `write_lock`.
        drop(stream);
        drop(lock);
    }
}

struct SharedDownloadState {
    inner: Option<InnerDownloadState>,
    last_polled: tokio::time::Instant,
    timed_out: bool,
    timeout_emitted: bool,
    waker: Option<Waker>,
}

struct GuardedDownloadStream {
    shared: Arc<Mutex<SharedDownloadState>>,
    watchdog: Option<tokio::task::JoinHandle<()>>,
}

impl GuardedDownloadStream {
    fn new(stream: FrameStream, lock: LockGuard, idle_timeout: Option<Duration>) -> Self {
        let shared = Arc::new(Mutex::new(SharedDownloadState {
            inner: Some(InnerDownloadState { stream, lock }),
            last_polled: tokio::time::Instant::now(),
            timed_out: false,
            timeout_emitted: false,
            waker: None,
        }));

        let watchdog = idle_timeout.filter(|d| !d.is_zero()).map(|idle_timeout| {
            let watchdog_shared = Arc::clone(&shared);
            tokio::spawn(async move {
                loop {
                    let sleep_target = {
                        let mut guard = watchdog_shared
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if guard.inner.is_none() {
                            return;
                        }
                        let Some(deadline) = guard.last_polled.checked_add(idle_timeout) else {
                            return;
                        };
                        let now = tokio::time::Instant::now();
                        if now >= deadline {
                            let inner = guard.inner.take();
                            guard.timed_out = true;
                            let waker = guard.waker.take();
                            drop(guard);
                            if let Some(inner) = inner {
                                inner.close_ordered();
                            }
                            if let Some(waker) = waker {
                                waker.wake();
                            }
                            return;
                        }
                        let remaining = deadline - now;
                        now.checked_add(remaining.max(Duration::from_millis(1)))
                    };
                    let Some(sleep_target) = sleep_target else {
                        return;
                    };
                    tokio::time::sleep_until(sleep_target).await;
                }
            })
        });

        Self { shared, watchdog }
    }
}

impl Stream for GuardedDownloadStream {
    type Item = io::Result<BytesFrame>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let mut guard = this
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if guard.timed_out {
            if !guard.timeout_emitted {
                guard.timeout_emitted = true;
                return Poll::Ready(Some(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    DOWNLOAD_IDLE_TIMEOUT_MESSAGE,
                ))));
            }
            return Poll::Ready(None);
        }

        let Some(inner) = guard.inner.as_mut() else {
            return Poll::Ready(None);
        };

        let poll = inner.stream.as_mut().poll_next(cx);
        guard.last_polled = tokio::time::Instant::now();

        match poll {
            Poll::Ready(Some(item)) => {
                guard.waker = None;
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => {
                let finished = guard.inner.take();
                guard.waker = None;
                drop(guard);
                if let Some(handle) = this.watchdog.take() {
                    handle.abort();
                }
                if let Some(inner) = finished {
                    inner.close_ordered();
                }
                Poll::Ready(None)
            }
            Poll::Pending => {
                if guard
                    .waker
                    .as_ref()
                    .is_none_or(|existing| !existing.will_wake(cx.waker()))
                {
                    guard.waker = Some(cx.waker().clone());
                }
                Poll::Pending
            }
        }
    }
}

impl Drop for GuardedDownloadStream {
    fn drop(&mut self) {
        if let Some(handle) = self.watchdog.take() {
            handle.abort();
        }
        let inner = {
            let mut guard = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.waker = None;
            guard.inner.take()
        };
        if let Some(inner) = inner {
            inner.close_ordered();
        }
    }
}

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
            // Streaming outlives the handler. Keep the shared lock until EOF,
            // response cancellation, or download idle timeout, so a writer cannot
            // truncate this snapshot and DELETE/finalization cannot replace its
            // backing file while it is read.
            let body = res.take_body();
            let frame_stream: FrameStream = Box::pin(body.map(|frame| frame.map(BytesFrame)));
            res.stream(GuardedDownloadStream::new(
                frame_stream,
                lock,
                opts.download_idle_timeout,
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
    let frame_stream: FrameStream = Box::pin(capped.map(|chunk| chunk.map(BytesFrame::data)));
    res.stream(GuardedDownloadStream::new(
        frame_stream,
        lock,
        opts.download_idle_timeout,
    ));
}

pub(crate) fn get_handler() -> Router {
    Router::with_path("{id}")
        .filter(TusMethodFilter(Method::GET))
        .goal(get)
}
