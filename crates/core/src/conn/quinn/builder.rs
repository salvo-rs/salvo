//! HTTP/3 support.
use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter};
use std::future::{Future, pending};
use std::io::{Error as IoError, ErrorKind, Result as IoResult};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::poll_fn;
use futures_util::stream::{FuturesUnordered, StreamExt};
use salvo_http3::ConnectionState;
use salvo_http3::error::{Code, ConnectionError, LocalError, StreamError};
use salvo_http3::ext::Protocol;
use salvo_http3::quic::ConnectionErrorIncoming;
use salvo_http3::server::RequestStream;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::conn::ctrl::ConnState;
use crate::http::Method;
use crate::http::body::{H3ReqBody, ReqBody, ResBody};
use crate::http::request::PendingWebTransport;
use crate::proto::WebTransportSession;

fn take_unique_arc_extension<T>(
    extensions: &mut http::Extensions,
    name: &'static str,
) -> IoResult<Option<T>>
where
    T: Send + Sync + 'static,
{
    match extensions.remove::<Arc<T>>() {
        Some(value) => Arc::into_inner(value)
            .map(Some)
            .ok_or_else(|| IoError::other(format!("{name} is still shared"))),
        None => Ok(None),
    }
}

async fn resolve_with_header_timeout<T>(
    header_timeout: Option<Duration>,
    fut: impl Future<Output = T>,
) -> Option<T> {
    if let Some(timeout) = header_timeout {
        if let Ok(resolved) = tokio::time::timeout(timeout, fut).await {
            Some(resolved)
        } else {
            tracing::debug!("HTTP/3 request stream timed out waiting for HEADERS frame");
            None
        }
    } else {
        Some(fut.await)
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum HandshakeTimeoutOverride {
    #[default]
    InheritFuse,
    Explicit(Option<Duration>),
}

/// Builder used to serve HTTP/3 connections.
pub struct Builder {
    inner: salvo_http3::server::Builder,
    pub(crate) auto_alt_svc_header: bool,
    web_transport_handshake_timeout: HandshakeTimeoutOverride,
}

impl Debug for Builder {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builder").finish()
    }
}
impl Deref for Builder {
    type Target = salvo_http3::server::Builder;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl DerefMut for Builder {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}
impl Builder {
    /// Create a new builder.
    #[must_use]
    pub fn new() -> Self {
        let mut builder = salvo_http3::server::builder();
        builder
            .max_field_section_size(256 * 1024)
            .enable_webtransport(true)
            .enable_extended_connect(true)
            .enable_datagram(true)
            .max_webtransport_sessions(1)
            .max_buffered_extension_streams(16)
            // h3 0.0.8 can leave aioquic/curl clients waiting for stream end
            // when a GREASE frame is sent just before finishing the response.
            .send_grease(false);
        Self {
            inner: builder,
            auto_alt_svc_header: true,
            web_transport_handshake_timeout: HandshakeTimeoutOverride::InheritFuse,
        }
    }
}

impl Builder {
    /// Configure whether to automatically include the `Alt-Svc` header in HTTP responses.
    ///
    /// If set to `true`, an `Alt-Svc` header will be included in the response.
    /// Note that if an `Alt-Svc` header is already explicitly set in the handlers,
    /// the handler's header will overwrite this automated one.
    ///
    /// The automatically generated header follows this format:
    /// ```text
    /// h3=":{port}"; ma=2592000,h3-29=":{port}"; ma=2592000
    /// ```
    ///
    /// By default, this is set to `true`.
    pub fn auto_alt_svc_header(&mut self, enabled: bool) -> &mut Self {
        self.auto_alt_svc_header = enabled;
        self
    }

    /// Configure the maximum time a WebTransport `CONNECT` handler will wait for the peer's
    /// HTTP/3 `SETTINGS` frame while establishing a session.
    ///
    /// Pass `None` to disable this deadline. When left unset on [`Builder`], connections inherit
    /// [`FuseConfig::web_transport_handshake_timeout`](crate::fuse::FuseConfig::web_transport_handshake_timeout)
    /// (10 seconds by default, or `None` when fuse protection is disabled). Setting a value here
    /// overrides the connection's [`FuseConfig`](crate::fuse::FuseConfig).
    pub fn web_transport_handshake_timeout(
        &mut self,
        timeout: impl Into<Option<Duration>>,
    ) -> &mut Self {
        self.web_transport_handshake_timeout = HandshakeTimeoutOverride::Explicit(timeout.into());
        self
    }

    fn effective_web_transport_handshake_timeout(
        &self,
        fuse_config: Option<crate::fuse::FuseConfig>,
    ) -> Option<Duration> {
        match self.web_transport_handshake_timeout {
            HandshakeTimeoutOverride::Explicit(timeout) => timeout,
            HandshakeTimeoutOverride::InheritFuse => {
                fuse_config.and_then(|config| config.web_transport_handshake_timeout)
            }
        }
    }

    /// Serve an HTTP/3 connection.
    pub async fn serve_connection(
        &self,
        conn: crate::conn::quinn::QuinnConnection,
        hyper_handler: crate::service::HyperHandler,
        graceful_stop_token: Option<CancellationToken>,
    ) -> IoResult<()> {
        let web_transport_handshake_timeout =
            self.effective_web_transport_handshake_timeout(hyper_handler.fuse_config);
        let header_timeout = hyper_handler
            .fuse_config
            .and_then(|config| config.http1_header_timeout);
        let conn_ctrl = hyper_handler.conn_ctrl.clone();
        let crate::conn::quinn::QuinnConnection {
            inner,
            raw: raw_conn,
            handshake,
        } = conn;
        // A connection without a completed handshake has no requests to drain. Close it
        // promptly on graceful stop instead of keeping the server alive until it times out.
        let handshake_completed = tokio::select! {
            completed = handshake => completed,
            _ = async {
                if let Some(token) = &graceful_stop_token {
                    token.cancelled().await;
                } else {
                    pending::<()>().await;
                }
            } => {
                raw_conn.close(0u32.into(), b"server shutting down");
                return Ok(());
            }
        };
        if !handshake_completed {
            raw_conn.close(0u32.into(), b"handshake timed out");
            return Ok(());
        }
        if let Some(tls_info) = crate::conn::TlsInfo::from_quinn(&raw_conn) {
            conn_ctrl.set_tls_info(tls_info);
        }
        let mut conn = match self
            .inner
            .build::<salvo_http3::quinn::Connection, bytes::Bytes>(inner)
            .await
        {
            Ok(conn) => conn,
            Err(error) => return finish_connection("invalid connection", error),
        };

        // Own every request task for the connection's entire lifetime. Dropping
        // this future (including a server force-stop) or aborting the connection
        // cancels pending handlers instead of detaching them from the connection.
        let mut requests = JoinSet::new();
        // Resolving a request waits for its HEADERS frame. Keep those futures
        // owned by the connection. HTTP-only peers resolve them independently;
        // WebTransport peers retain sequential acceptance so early WT streams
        // remain available when their CONNECT handler takes over the connection.
        let mut resolving = FuturesUnordered::new();
        let mut shutting_down = false;
        let mut accept_done = false;
        loop {
            if (shutting_down || accept_done) && resolving.is_empty() && requests.is_empty() {
                if shutting_down {
                    raw_conn.close(0u32.into(), b"graceful shutdown");
                }
                break;
            }
            let waiting_headers = !resolving.is_empty();
            let resolved = tokio::select! {
                accepted = poll_fn(|cx| {
                    if waiting_headers {
                        match conn.settings() {
                            Cow::Borrowed(settings) if settings.enable_webtransport() => {
                                // Keep bidi acceptance paused for early WebTransport streams while
                                // still driving peer control frames (GOAWAY / protocol errors).
                                while let Poll::Ready(result) = conn.inner.poll_control(cx) {
                                    match result {
                                        Ok(salvo_http3::proto::frame::Frame::Goaway(_)) => {
                                            conn.set_closing();
                                        }
                                        Ok(_) => {}
                                        Err(error) => return Poll::Ready(Some(Err(error))),
                                    }
                                }
                                return Poll::Pending;
                            }
                            Cow::Owned(_) => {
                                // SETTINGS may arrive after a request on another stream.
                                // Drive their arrival without accepting a second stream,
                                // while the first request can still resolve immediately.
                                return conn.inner.poll_control(cx).map(|result| match result {
                                    Ok(_) => None,
                                    Err(error) => Some(Err(error)),
                                });
                            }
                            Cow::Borrowed(_) => {}
                        }
                    }
                    let accepted = conn.accept();
                    tokio::pin!(accepted);
                    accepted.poll(cx).map(Some)
                }), if !accept_done => {
                    let Some(accepted) = accepted else {
                        continue;
                    };
                    match accepted {
                        Ok(Some(resolver)) => resolving.push(resolve_with_header_timeout(
                            header_timeout,
                            resolver.resolve_request(),
                        )),
                        Ok(None) => {
                            accept_done = true;
                        }
                        Err(error) => {
                            if is_benign_connection_close(&error) {
                                tracing::debug!(%error, "HTTP/3 connection closed");
                            } else {
                                tracing::error!("Connection errored with {}", error);
                            }
                            return Ok(());
                        }
                    }
                    None
                }
                _ = raw_conn.closed(), if accept_done => return Ok(()),
                resolved = resolving.next(), if !resolving.is_empty() => resolved.flatten(),
                completed = requests.join_next(), if !requests.is_empty() => {
                    if let Some(Err(error)) = completed {
                        tracing::error!(?error, "HTTP/3 request task failed");
                    }
                    None
                }
                state = async {
                    if shutting_down {
                        conn_ctrl.aborted().await
                    } else {
                        conn_ctrl.notified().await
                    }
                } => {
                    match state {
                        ConnState::Abort => {
                            raw_conn.close(0u32.into(), b"aborted by handler");
                            return Ok(());
                        }
                        ConnState::GracefulShutdown => {
                            // Stay abortable while the GOAWAY is sent: a handler may escalate
                            // graceful shutdown to an abort, which must still close promptly.
                            tokio::select! {
                                result = conn.shutdown(0) => {
                                    if let Err(error) = result {
                                        return finish_connection("failed to shutdown HTTP/3 connection", error);
                                    }
                                    shutting_down = true;
                                }
                                _ = conn_ctrl.aborted() => {
                                    raw_conn.close(0u32.into(), b"aborted by handler");
                                    return Ok(());
                                }
                            }
                        }
                        ConnState::Running => {}
                    }
                    None
                }
                _ = async {
                    if let Some(token) = &graceful_stop_token {
                        token.cancelled().await;
                    } else {
                        pending::<()>().await;
                    }
                }, if !shutting_down => {
                    conn_ctrl.graceful_shutdown();
                    // As in the handler-initiated branch, a handler abort during the GOAWAY
                    // must still tear the connection down immediately.
                    tokio::select! {
                        result = conn.shutdown(0) => {
                            if let Err(error) = result {
                                return finish_connection("failed to shutdown HTTP/3 connection", error);
                            }
                            shutting_down = true;
                        }
                        _ = conn_ctrl.aborted() => {
                            raw_conn.close(0u32.into(), b"aborted by handler");
                            return Ok(());
                        }
                    }
                    None
                }
            };
            let Some(resolved) = resolved else {
                continue;
            };
            match resolved {
                Ok((request, mut stream)) => {
                    let Ok(length) = announced_content_length(request.headers()) else {
                        let code = salvo_http3::error::Code::H3_MESSAGE_ERROR;
                        stream.stop_sending(code);
                        stream.stop_stream(code);
                        continue;
                    };
                    let hyper_handler = hyper_handler.clone();
                    tracing::debug!(method = %request.method(), path = request.uri().path(), "new request");
                    match request.method() {
                        &Method::CONNECT
                            if request.extensions().get::<Protocol>()
                                == Some(&Protocol::WEB_TRANSPORT) =>
                        {
                            // The session owns the HTTP/3 connection until its handler
                            // returns. Signal it without dropping its in-flight work.
                            let session = process_web_transport(
                                conn,
                                request,
                                stream,
                                hyper_handler,
                                raw_conn.clone(),
                                web_transport_handshake_timeout,
                            );
                            tokio::pin!(session);
                            let processed = loop {
                                tokio::select! {
                                    result = &mut session => break result?,
                                    _ = raw_conn.closed() => return Ok(()),
                                    _ = conn_ctrl.aborted() => {
                                        raw_conn.close(0u32.into(), b"aborted by handler");
                                        return Ok(());
                                    }
                                    _ = async {
                                        if let Some(token) = &graceful_stop_token {
                                            token.cancelled().await;
                                        } else {
                                            pending::<()>().await;
                                        }
                                    }, if !conn_ctrl.is_graceful_shutdown() => {
                                        conn_ctrl.graceful_shutdown();
                                    }
                                    completed = requests.join_next(), if !requests.is_empty() => {
                                        if let Some(Err(error)) = completed {
                                            tracing::error!(?error, "HTTP/3 request task failed");
                                        }
                                    }
                                }
                            };
                            if let Some(c) = processed {
                                conn = c;
                            } else {
                                return Ok(());
                            }
                        }
                        _ => {
                            let request_conn_ctrl = hyper_handler.conn_ctrl.clone();
                            requests.spawn(async move {
                                tokio::select! {
                                    result = process_request(request, stream, hyper_handler, length) => {
                                        if let Err(error) = result {
                                            if error.kind() == ErrorKind::ConnectionAborted {
                                                tracing::debug!(?error, "HTTP/3 request cancelled or closed by peer");
                                            } else {
                                                tracing::error!(?error, "process request failed");
                                            }
                                        }
                                    }
                                    _ = request_conn_ctrl.aborted() => {
                                        // The connection loop closes QUIC. End
                                        // the request without retaining the
                                        // deliberately pending service future.
                                    }
                                }
                            });
                        }
                    }
                }
                Err(error) => {
                    if is_benign_stream_close(&error) {
                        tracing::debug!(
                            ?error,
                            "HTTP/3 request stream closed before headers completed"
                        );
                    } else {
                        tracing::error!("error resolving request: {error:?}");
                    }
                }
            }
        }
        Ok(())
    }
}

struct RawConnGuard {
    raw_conn: Option<crate::proto::quinn::Connection>,
}

impl RawConnGuard {
    fn new(raw_conn: crate::proto::quinn::Connection) -> Self {
        Self {
            raw_conn: Some(raw_conn),
        }
    }

    fn disarm(&mut self) {
        self.raw_conn = None;
    }
}

impl Drop for RawConnGuard {
    fn drop(&mut self) {
        if let Some(raw_conn) = self.raw_conn.take()
            && raw_conn.close_reason().is_none()
        {
            raw_conn.close(
                super::h3_code_to_varint(Code::H3_REQUEST_CANCELLED),
                b"WebTransport session cancelled",
            );
        }
    }
}

async fn process_web_transport(
    conn: salvo_http3::server::Connection<salvo_http3::quinn::Connection, Bytes>,
    request: hyper::Request<()>,
    mut stream: RequestStream<salvo_http3::quinn::BidiStream<Bytes>, Bytes>,
    hyper_handler: crate::service::HyperHandler,
    raw_conn: crate::proto::quinn::Connection,
    handshake_timeout: Option<Duration>,
) -> IoResult<Option<salvo_http3::server::Connection<salvo_http3::quinn::Connection, Bytes>>> {
    if !valid_webtransport_target(request.uri()) {
        let code = salvo_http3::error::Code::H3_MESSAGE_ERROR;
        stream.stop_sending(code);
        stream.stop_stream(code);
        return Ok(Some(conn));
    }

    let (parts, _body) = request.into_parts();
    let mut request = hyper::Request::from_parts(parts, ReqBody::None);
    request
        .extensions_mut()
        .insert(Arc::new(PendingWebTransport {
            conn: Mutex::new(conn),
            stream,
            raw_conn: raw_conn.clone(),
            handshake_timeout,
        }));
    request.extensions_mut().insert(raw_conn.clone());

    let response_fut = hyper::service::Service::call(&hyper_handler, request);
    tokio::pin!(response_fut);
    // Declare `close_guard` *after* `response_fut` so if this future is dropped mid-request
    // (e.g. forceful server stop), `close_guard` drops before `h3::server::Connection::drop`.
    let mut close_guard = RawConnGuard::new(raw_conn);

    let mut response = response_fut
        .await
        .map_err(|e| IoError::other(format!("failed to call hyper service : {e}")))?;

    if let Some(session) = take_unique_arc_extension::<
        WebTransportSession<salvo_http3::quinn::Connection, Bytes>,
    >(response.extensions_mut(), "WebTransport session")?
    {
        // `WebTransportSession::accept` already sent the successful CONNECT response. Restore the
        // connection without passing its stream through the normal response writer, which would
        // send a second response on the accepted CONNECT stream.
        let (server_conn, _connect_stream) = session.split();
        let conn = server_conn
            .into_inner()
            .map_err(|e| IoError::other(format!("failed to get conn : {e}")))?;
        close_guard.disarm();
        return Ok(Some(conn));
    }

    let Some(PendingWebTransport {
        conn, mut stream, ..
    }) = take_unique_arc_extension::<PendingWebTransport>(
        response.extensions_mut(),
        "WebTransport upgrade",
    )?
    else {
        // `PendingWebTransport` was consumed by `Request::web_transport_mut()`, so `conn`
        // was moved into `WebTransportSession::accept` and dropped without producing an
        // established session. `close_guard` closes `raw_conn` unless a more specific
        // close code (such as `H3_SETTINGS_ERROR` on handshake timeout) was already sent.
        return Ok(None);
    };
    let conn = conn
        .into_inner()
        .map_err(|e| IoError::other(format!("failed to get conn : {e}")))?;

    if let Err(error) = send_response(&mut stream, response).await {
        // A rejected CONNECT response still owns the connection. A failure on
        // its stream must not discard it or interrupt sibling requests.
        if error.kind() == ErrorKind::ConnectionAborted {
            tracing::debug!(?error, "WebTransport response cancelled or closed by peer");
        } else {
            tracing::error!(?error, "unable to send WebTransport response");
        }
    }

    close_guard.disarm();
    Ok(Some(conn))
}

fn valid_webtransport_target(uri: &http::Uri) -> bool {
    uri.scheme() == Some(&http::uri::Scheme::HTTPS)
        && uri
            .authority()
            .is_some_and(crate::http::request::is_valid_http_authority)
        && uri.path().starts_with('/')
}

/// A missing length permits streaming. An invalid length is a message error.
fn announced_content_length(headers: &http::HeaderMap) -> Result<Option<u64>, ()> {
    let mut values = headers.get_all(http::header::CONTENT_LENGTH).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| ())?;
    if values.next().is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    value.parse().map(Some).map_err(|_| ())
}

async fn process_request<S>(
    request: hyper::Request<()>,
    stream: RequestStream<S, Bytes>,
    hyper_handler: crate::service::HyperHandler,
    length: Option<u64>,
) -> IoResult<()>
where
    S: salvo_http3::quic::BidiStream<Bytes> + Send + Unpin + 'static,
    <S as salvo_http3::quic::BidiStream<Bytes>>::SendStream: Send,
    <S as salvo_http3::quic::BidiStream<Bytes>>::RecvStream: Send + Sync + Unpin,
{
    let (mut tx, rx) = stream.split();
    let (parts, _body) = request.into_parts();
    let body = H3ReqBody::new(rx).content_length(length);
    let request = hyper::Request::from_parts(parts, ReqBody::from(body));

    let response = hyper::service::Service::call(&hyper_handler, request)
        .await
        .map_err(|e| IoError::other(format!("failed to call hyper service : {e}")))?;

    send_response(&mut tx, response).await
}

// The peer can close the transport while we send SETTINGS or GOAWAY, before
// the accept loop has a chance to observe the same connection error.
fn finish_connection(context: &'static str, error: ConnectionError) -> IoResult<()> {
    if is_benign_connection_close(&error) {
        tracing::debug!(%error, context, "HTTP/3 connection closed");
        Ok(())
    } else {
        Err(IoError::other(format!("{context}: {error}")))
    }
}

#[allow(clippy::unneeded_struct_pattern)] // LocalError::Closing is non-exhaustive.
fn is_benign_connection_close(error: &ConnectionError) -> bool {
    error.is_h3_no_error()
        || matches!(
            error,
            ConnectionError::Timeout
                | ConnectionError::Remote(ConnectionErrorIncoming::Timeout)
                | ConnectionError::Local {
                    error: LocalError::Closing { .. },
                    ..
                }
        )
}

fn is_benign_stream_close(error: &StreamError) -> bool {
    match error {
        StreamError::ConnectionError(error) => is_benign_connection_close(error),
        StreamError::RemoteTerminate {
            code: Code::H3_REQUEST_CANCELLED,
            ..
        }
        | StreamError::RemoteClosing => true,
        _ => error.is_h3_no_error(),
    }
}

// Keep the response writer shared by ordinary requests and rejected
// WebTransport CONNECT requests. This narrow interface also permits bounded I/O tests.
trait ResponseStream {
    type Error: std::error::Error + Send + Sync + 'static;

    fn is_peer_cancelled(error: &Self::Error) -> bool;

    fn send_response(
        &mut self,
        response: http::Response<()>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn send_data(&mut self, data: Bytes) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn send_trailers(
        &mut self,
        trailers: http::HeaderMap,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn finish(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn stop_stream(&mut self);
    fn cancel_stream(&mut self);
}

impl<S> ResponseStream for RequestStream<S, Bytes>
where
    S: salvo_http3::quic::SendStream<Bytes> + Send,
{
    type Error = StreamError;

    fn is_peer_cancelled(error: &Self::Error) -> bool {
        is_benign_stream_close(error)
    }

    async fn send_response(&mut self, response: http::Response<()>) -> Result<(), Self::Error> {
        Self::send_response(self, response).await
    }

    async fn send_data(&mut self, data: Bytes) -> Result<(), Self::Error> {
        Self::send_data(self, data).await
    }

    async fn send_trailers(&mut self, trailers: http::HeaderMap) -> Result<(), Self::Error> {
        Self::send_trailers(self, trailers).await
    }

    async fn finish(&mut self) -> Result<(), Self::Error> {
        Self::finish(self).await
    }

    fn stop_stream(&mut self) {
        Self::stop_stream(self, Code::H3_INTERNAL_ERROR);
    }

    fn cancel_stream(&mut self) {
        Self::stop_stream(self, Code::H3_REQUEST_CANCELLED);
    }
}

fn wrap_stream_error<S: ResponseStream>(context: &'static str, error: S::Error) -> IoError {
    let kind = if S::is_peer_cancelled(&error) {
        ErrorKind::ConnectionAborted
    } else {
        ErrorKind::Other
    };
    IoError::new(kind, format!("{context}: {error}"))
}

async fn send_response<S: ResponseStream + Send>(
    stream: &mut S,
    response: http::Response<ResBody>,
) -> IoResult<()> {
    let (parts, mut body) = response.into_parts();
    let result = async {
        stream
            .send_response(http::Response::from_parts(parts, ()))
            .await
            .map_err(|e| wrap_stream_error::<S>("failed to send response", e))?;
        tracing::debug!("response to connection successful");

        while let Some(frame) = body.next().await {
            let frame = frame?;
            if frame.is_data() {
                stream
                    .send_data(frame.into_data().unwrap_or_default())
                    .await
                    .map_err(|e| wrap_stream_error::<S>("failed to send data", e))?;
            } else {
                stream
                    .send_trailers(frame.into_trailers().unwrap_or_default())
                    .await
                    .map_err(|e| wrap_stream_error::<S>("failed to send trailers", e))?;
            }
        }
        stream
            .finish()
            .await
            .map_err(|e| wrap_stream_error::<S>("failed to finish stream", e))
    }
    .await;
    if let Err(ref error) = result {
        // Do not signal a successful end for a truncated response. Reset only
        // this response stream, and release the body without polling it again.
        if error.kind() == ErrorKind::ConnectionAborted {
            stream.cancel_stream();
        } else {
            stream.stop_stream();
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::Context;

    use futures_util::Stream;

    use super::*;

    #[test]
    fn webtransport_requires_an_absolute_https_target() {
        for target in [
            "/chat",
            "example.org:443",
            "http://example.org/chat",
            "https://user@example.org/chat",
            "https://example.org:65536/chat",
            "https://example.org:99999/chat",
            "https://example.org:/chat",
        ] {
            assert!(!valid_webtransport_target(&target.parse().unwrap()));
        }
        assert!(valid_webtransport_target(
            &"https://example.org/chat".parse().unwrap()
        ));
        assert!(valid_webtransport_target(
            &"https://example.org:443/chat".parse().unwrap()
        ));
    }

    #[test]
    fn content_length_distinguishes_missing_from_invalid() {
        let mut headers = http::HeaderMap::new();
        assert_eq!(announced_content_length(&headers), Ok(None));
        for bad in ["", "+3", "3, 4", "3x", "18446744073709551616"] {
            headers.insert("content-length", bad.parse().unwrap());
            assert!(announced_content_length(&headers).is_err());
        }
        headers.insert("content-length", "0".parse().unwrap());
        assert_eq!(announced_content_length(&headers), Ok(Some(0)));
        headers.append("content-length", "5".parse().unwrap());
        assert!(announced_content_length(&headers).is_err());
    }
    use crate::http::body::{BytesFrame, Frame};

    #[derive(Default)]
    struct MockResponseStream {
        fail_at: Option<&'static str>,
        fail_kind: Option<ErrorKind>,
        events: Vec<&'static str>,
        data: Vec<Bytes>,
        trailers: Option<http::HeaderMap>,
    }

    impl MockResponseStream {
        fn record(&mut self, operation: &'static str) -> IoResult<()> {
            self.events.push(operation);
            if self.fail_at == Some(operation) {
                let kind = self.fail_kind.unwrap_or(ErrorKind::Other);
                Err(IoError::new(kind, format!("{operation} I/O error")))
            } else {
                Ok(())
            }
        }
    }

    impl ResponseStream for MockResponseStream {
        type Error = IoError;

        fn is_peer_cancelled(error: &Self::Error) -> bool {
            error.kind() == ErrorKind::ConnectionAborted
        }

        async fn send_response(&mut self, _: http::Response<()>) -> IoResult<()> {
            self.record("response")
        }

        async fn send_data(&mut self, data: Bytes) -> IoResult<()> {
            self.data.push(data);
            self.record("data")
        }

        async fn send_trailers(&mut self, trailers: http::HeaderMap) -> IoResult<()> {
            self.trailers = Some(trailers);
            self.record("trailers")
        }

        async fn finish(&mut self) -> IoResult<()> {
            self.record("finish")
        }

        fn stop_stream(&mut self) {
            self.events.push("stop");
        }

        fn cancel_stream(&mut self) {
            self.events.push("cancel");
        }
    }

    struct BoundedBody {
        frames: VecDeque<IoResult<BytesFrame>>,
        polls: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl Stream for BoundedBody {
        type Item = IoResult<BytesFrame>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(self.frames.pop_front())
        }
    }

    impl Drop for BoundedBody {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    fn tracked_response(
        frames: impl IntoIterator<Item = IoResult<BytesFrame>>,
    ) -> (http::Response<ResBody>, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let body = BoundedBody {
            frames: frames.into_iter().collect(),
            polls: polls.clone(),
            dropped: dropped.clone(),
        };
        (http::Response::new(ResBody::stream(body)), polls, dropped)
    }

    fn trailers() -> http::HeaderMap {
        let mut trailers = http::HeaderMap::new();
        trailers.insert("x-checksum", "complete".parse().unwrap());
        trailers
    }

    fn complete_body() -> [IoResult<BytesFrame>; 3] {
        [
            Ok(BytesFrame::data("first")),
            Ok(BytesFrame::data("second")),
            Ok(BytesFrame(Frame::trailers(trailers()))),
        ]
    }

    #[tokio::test]
    async fn response_writer_stops_at_first_io_error_and_drops_body() {
        for (operation, expected_polls, expected_events) in [
            ("response", 0, vec!["response", "stop"]),
            ("data", 1, vec!["response", "data", "stop"]),
            (
                "trailers",
                3,
                vec!["response", "data", "data", "trailers", "stop"],
            ),
            (
                "finish",
                4,
                vec!["response", "data", "data", "trailers", "finish", "stop"],
            ),
        ] {
            let mut stream = MockResponseStream {
                fail_at: Some(operation),
                ..Default::default()
            };
            let (response, polls, dropped) = tracked_response(complete_body());

            let error = send_response(&mut stream, response).await.unwrap_err();

            assert!(
                error
                    .to_string()
                    .contains(&format!("{operation} I/O error"))
            );
            assert_eq!(stream.events, expected_events, "{operation}");
            assert_eq!(polls.load(Ordering::SeqCst), expected_polls, "{operation}");
            assert!(dropped.load(Ordering::SeqCst), "{operation}");
        }
    }

    #[tokio::test]
    async fn response_writer_resets_on_body_error_without_reading_later_frames() {
        let mut stream = MockResponseStream::default();
        let (response, polls, dropped) = tracked_response([
            Ok(BytesFrame::data("first")),
            Err(IoError::other("body error")),
            Ok(BytesFrame::data("unread")),
        ]);

        let error = send_response(&mut stream, response).await.unwrap_err();

        assert!(error.to_string().contains("body error"));
        assert_eq!(stream.events, ["response", "data", "stop"]);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn response_writer_finishes_complete_body_and_trailers() {
        let mut stream = MockResponseStream::default();
        let (response, polls, dropped) = tracked_response(complete_body());

        send_response(&mut stream, response).await.unwrap();

        assert_eq!(
            stream.events,
            ["response", "data", "data", "trailers", "finish"]
        );
        assert_eq!(stream.data, [Bytes::from("first"), Bytes::from("second")]);
        assert_eq!(stream.trailers, Some(trailers()));
        assert_eq!(polls.load(Ordering::SeqCst), 4);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn response_writer_finishes_empty_response() {
        let mut stream = MockResponseStream::default();

        send_response(&mut stream, http::Response::new(ResBody::None))
            .await
            .unwrap();

        assert_eq!(stream.events, ["response", "finish"]);
    }

    #[test]
    #[tracing_test::traced_test]
    fn setup_and_shutdown_preserve_protocol_errors_but_accept_idle_close() {
        finish_connection("setup", ConnectionError::Timeout).expect("idle close");
        finish_connection(
            "shutdown",
            ConnectionError::Remote(ConnectionErrorIncoming::Timeout),
        )
        .expect("peer timeout");
        assert!(logs_contain("HTTP/3 connection closed"));

        let error = finish_connection(
            "shutdown",
            ConnectionError::Remote(ConnectionErrorIncoming::ApplicationClose {
                error_code: Code::H3_INTERNAL_ERROR.value(),
            }),
        )
        .expect_err("protocol failure");
        assert!(error.to_string().starts_with("shutdown: "));
    }

    #[test]
    fn connection_and_stream_errors_share_the_same_close_policy() {
        for (error, benign) in [
            (ConnectionError::Timeout, true),
            (
                ConnectionError::Remote(ConnectionErrorIncoming::Timeout),
                true,
            ),
            (
                ConnectionError::Remote(ConnectionErrorIncoming::ConnectionClosed {
                    error_code: 0,
                }),
                true,
            ),
            (
                ConnectionError::Remote(ConnectionErrorIncoming::ApplicationClose {
                    error_code: Code::H3_INTERNAL_ERROR.value(),
                }),
                false,
            ),
        ] {
            assert_eq!(is_benign_connection_close(&error), benign);
            assert_eq!(
                is_benign_stream_close(&StreamError::ConnectionError(error)),
                benign
            );
        }
    }

    #[test]
    fn remote_stream_reset_distinguishes_cancellation_from_protocol_errors() {
        assert!(is_benign_stream_close(&StreamError::RemoteClosing));
        for (code, benign) in [
            (Code::H3_NO_ERROR, true),
            (Code::H3_REQUEST_CANCELLED, true),
            (Code::H3_INTERNAL_ERROR, false),
        ] {
            assert_eq!(
                is_benign_stream_close(&StreamError::RemoteTerminate { code }),
                benign
            );
        }
    }

    #[tokio::test]
    async fn response_writer_cancels_stream_on_peer_abort_and_preserves_error_kind() {
        for (operation, expected_polls, expected_events) in [
            ("response", 0, vec!["response", "cancel"]),
            ("data", 1, vec!["response", "data", "cancel"]),
            (
                "trailers",
                3,
                vec!["response", "data", "data", "trailers", "cancel"],
            ),
            (
                "finish",
                4,
                vec!["response", "data", "data", "trailers", "finish", "cancel"],
            ),
        ] {
            let mut stream = MockResponseStream {
                fail_at: Some(operation),
                fail_kind: Some(ErrorKind::ConnectionAborted),
                ..Default::default()
            };
            let (response, polls, dropped) = tracked_response(complete_body());

            let error = send_response(&mut stream, response).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::ConnectionAborted, "{operation}");
            assert_eq!(stream.events, expected_events, "{operation}");
            assert_eq!(polls.load(Ordering::SeqCst), expected_polls, "{operation}");
            assert!(dropped.load(Ordering::SeqCst), "{operation}");
        }
    }

    #[derive(Debug, Eq, PartialEq)]
    struct NonClone(&'static str);

    #[test]
    fn take_unique_arc_extension_returns_owned_value() {
        let mut extensions = http::Extensions::new();
        extensions.insert(Arc::new(NonClone("session")));

        let value = take_unique_arc_extension::<NonClone>(&mut extensions, "test value")
            .expect("unique Arc should be unwrapped");

        assert_eq!(value, Some(NonClone("session")));
        assert!(extensions.get::<Arc<NonClone>>().is_none());
    }

    #[test]
    fn take_unique_arc_extension_rejects_shared_value() {
        let mut extensions = http::Extensions::new();
        let value = Arc::new(NonClone("session"));
        let _shared = value.clone();
        extensions.insert(value);

        let error = take_unique_arc_extension::<NonClone>(&mut extensions, "test value")
            .expect_err("shared Arc should not be silently discarded");

        assert_eq!(error.to_string(), "test value is still shared");
    }

    #[test]
    fn web_transport_handshake_timeout_inherits_fuse_unless_explicitly_overridden() {
        use crate::fuse::FuseConfig;

        let builder = Builder::new();
        assert_eq!(
            builder.effective_web_transport_handshake_timeout(Some(FuseConfig::default())),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            builder.effective_web_transport_handshake_timeout(Some(FuseConfig::disabled())),
            None
        );
        assert_eq!(
            builder.effective_web_transport_handshake_timeout(None),
            None
        );

        let mut custom = Builder::new();
        custom.web_transport_handshake_timeout(Duration::from_millis(200));
        assert_eq!(
            custom.effective_web_transport_handshake_timeout(Some(FuseConfig::default())),
            Some(Duration::from_millis(200))
        );
        assert_eq!(
            custom.effective_web_transport_handshake_timeout(None),
            Some(Duration::from_millis(200))
        );

        custom.web_transport_handshake_timeout(None);
        assert_eq!(
            custom.effective_web_transport_handshake_timeout(Some(FuseConfig::default())),
            None
        );
    }

    #[tokio::test]
    async fn resolve_with_header_timeout_drops_stalled_header_resolution() {
        assert_eq!(
            resolve_with_header_timeout(
                Some(Duration::from_millis(25)),
                std::future::pending::<u32>(),
            )
            .await,
            None
        );
        assert_eq!(
            resolve_with_header_timeout(Some(Duration::from_secs(1)), async { 42u32 }).await,
            Some(42)
        );
        assert_eq!(
            resolve_with_header_timeout(None, async { 7u32 }).await,
            Some(7)
        );
    }
}
