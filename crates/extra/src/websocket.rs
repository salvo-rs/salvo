// Copyright (c) 2018-2020 Sean McArthur
// Licensed under the MIT license http://opensource.org/licenses/MIT
// port from https://github.com/seanmonstar/warp/blob/master/src/filters/ws.rs

//! WebSocket implementation.
//!
//! Browser clients that pass the second `protocols` argument to `new WebSocket(url, protocols)`
//! send a `Sec-WebSocket-Protocol` header. Configure [`WebSocketUpgrade::protocols`] with the
//! server-supported subprotocols, or use [`WebSocketUpgrade::accept_any_protocol`] when the
//! server intentionally accepts any offered subprotocol. Otherwise the upgrade response will not
//! include `Sec-WebSocket-Protocol`.
//!
//! # Example
//!
//! ```no_run
//! use salvo_core::prelude::*;
//! use salvo_extra::websocket::WebSocketUpgrade;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Clone, Debug, Deserialize, Serialize)]
//! struct User {
//!     id: usize,
//!     name: String,
//! }
//! #[handler]
//! async fn connect(req: &mut Request, res: &mut Response) -> Result<(), StatusError> {
//!     let user = req.parse_queries::<User>();
//!     WebSocketUpgrade::new()
//!         .protocols(&["echo.v1"])
//!         .upgrade(req, res, |mut ws| async move {
//!             println!("{user:#?} ");
//!             while let Some(msg) = ws.recv().await {
//!                 let msg = if let Ok(msg) = msg {
//!                     msg
//!                 } else {
//!                     // client disconnected
//!                     return;
//!                 };
//!
//!                 if ws.send(msg).await.is_err() {
//!                     // client disconnected
//!                     return;
//!                 }
//!             }
//!         })
//!         .await
//! }
//!
//! #[handler]
//! async fn index(res: &mut Response) {
//!     res.render(Text::Html(INDEX_HTML));
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let router = Router::new().get(index).push(Router::with_path("ws").goal(connect));
//!
//!     let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
//!     Server::new(acceptor).serve(router).await;
//! }
//!
//! static INDEX_HTML: &str = r#"<!DOCTYPE html>
//! <html>
//!     <head>
//!         <title>WS</title>
//!     </head>
//!     <body>
//!         <h1>WS</h1>
//!         <div id="status">
//!             <p><em>Connecting...</em></p>
//!         </div>
//!         <script>
//!             const status = document.getElementById('status');
//!             const msg = document.getElementById('msg');
//!             const submit = document.getElementById('submit');
//!             const ws = new WebSocket(`ws://${location.host}/ws?id=123&name=chris`, 'echo.v1');
//!
//!             ws.onopen = function() {
//!                 status.innerHTML = '<p><em>Connected!</em></p>';
//!             };
//!         </script>
//!     </body>
//! </html>
//! "#;
//!```

use std::fmt::{self, Debug, Formatter};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use futures_util::sink::{Sink, SinkExt};
use futures_util::stream::{Stream, StreamExt};
use futures_util::{FutureExt, TryFutureExt, future};
use hyper::upgrade::OnUpgrade;
use salvo_core::http::header::{ORIGIN, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE};
use salvo_core::http::headers::{
    Connection, HeaderMapExt, SecWebsocketAccept, SecWebsocketKey, Upgrade,
};
use salvo_core::http::{Method, StatusCode, StatusError};
use salvo_core::rt::tokio::TokioIo;
use salvo_core::{Error, Request, Response};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::{CloseFrame, Utf8Bytes};
use tokio_tungstenite::tungstenite::protocol::{self, WebSocketConfig};

/// Default maximum WebSocket write buffer size (4 MiB) before applying backpressure / failing.
const DEFAULT_MAX_WRITE_BUFFER_SIZE: usize = 4 * 1024 * 1024;

#[inline]
fn default_websocket_config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    config.max_write_buffer_size = DEFAULT_MAX_WRITE_BUFFER_SIZE;
    config
}

/// Creates a WebSocket Handler.
/// Request:
/// - Method must be `GET`
/// - Header `connection` must be `upgrade`
/// - Header `upgrade` must be `websocket`
/// - Header `sec-websocket-version` must be `13`
/// - Header `sec-websocket-key` must be set.
///
/// Response:
/// - Status of `101 Switching Protocols`
/// - Header `connection: upgrade`
/// - Header `upgrade: websocket`
/// - Header `sec-websocket-accept` with the hash value of the received key.
#[allow(missing_debug_implementations)]
pub struct WebSocketUpgrade {
    config: Option<WebSocketConfig>,
    protocols: Vec<String>,
    accept_any: bool,
    origin_check: Option<OriginCheck>,
}

/// Policy for validating the `Origin` header of a WebSocket upgrade request.
enum OriginCheck {
    /// Exact, case-insensitive match against an allowlist; a missing `Origin` is rejected.
    Allowlist(Vec<String>),
    /// Custom predicate over the optional `Origin` header value.
    Predicate(Box<dyn Fn(Option<&str>) -> bool + Send + Sync>),
}

impl OriginCheck {
    fn allows(&self, origin: Option<&str>) -> bool {
        match self {
            Self::Allowlist(list) => {
                origin.is_some_and(|o| list.iter().any(|allowed| allowed.eq_ignore_ascii_case(o)))
            }
            Self::Predicate(predicate) => predicate(origin),
        }
    }
}

impl Default for WebSocketUpgrade {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl WebSocketUpgrade {
    /// Creates a new `WebSocketUpgrade`.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: None,
            protocols: Vec::new(),
            accept_any: false,
            origin_check: None,
        }
    }

    /// Creates a new `WebSocketUpgrade` with config.
    #[inline]
    #[must_use]
    pub fn with_config(config: WebSocketConfig) -> Self {
        Self {
            config: Some(config),
            protocols: Vec::new(),
            accept_any: false,
            origin_check: None,
        }
    }

    /// Set the list of supported `Sec-WebSocket-Protocol` values.
    ///
    /// During the upgrade handshake, the server will select the first protocol
    /// from the client's `Sec-WebSocket-Protocol` header that also appears in this
    /// list, and include it in the `101 Switching Protocols` response.
    ///
    /// If no overlap is found, no `Sec-WebSocket-Protocol` header is set in the response,
    /// and the connection still proceeds. This follows RFC 6455 §4.2.2.
    ///
    /// # Example
    ///
    /// ```ignore
    /// WebSocketUpgrade::new()
    ///     .protocols(&["graphql-ws", "graphql-transport-ws"])
    ///     .upgrade(req, res, |ws| async move { /* ... */ })
    ///     .await
    /// ```
    #[inline]
    #[must_use]
    pub fn protocols(mut self, protocols: &[&str]) -> Self {
        self.protocols = protocols.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    /// Accept any `Sec-WebSocket-Protocol` offered by the client without validation.
    ///
    /// The first protocol value from the client's `Sec-WebSocket-Protocol` header will
    /// be echoed back in the `101 Switching Protocols` response as-is.
    ///
    /// This is useful when the server intentionally accepts any offered WebSocket
    /// subprotocol identifier without enforcing an allowlist.
    ///
    /// `Sec-WebSocket-Protocol` is intended for subprotocol negotiation. Do not use it
    /// to carry authentication tokens, secrets, or other sensitive/dynamic data, since
    /// the selected value is echoed in the handshake response and may be exposed in logs
    /// or telemetry.
    ///
    /// If the client does not send a `Sec-WebSocket-Protocol` header, no header is set
    /// in the response and the connection proceeds normally.
    ///
    /// **Note:** If both `protocols()` and `accept_any_protocol()` are called,
    /// `accept_any_protocol()` takes precedence and the protocols list is ignored.
    ///
    /// # Example
    ///
    /// ```ignore
    /// WebSocketUpgrade::new()
    ///     .accept_any_protocol()
    ///     .upgrade(req, res, |ws| async move { /* ... */ })
    ///     .await
    /// ```
    #[inline]
    #[must_use]
    pub fn accept_any_protocol(mut self) -> Self {
        self.accept_any = true;
        self
    }

    /// Only allow the upgrade when the request's `Origin` header exactly matches
    /// one of `origins` (case-insensitive). A request with a missing or
    /// non-matching `Origin` is rejected with `403 Forbidden`.
    ///
    /// # Security
    ///
    /// Browsers attach an `Origin` header to cross-site WebSocket handshakes but,
    /// unlike `fetch`, the same-origin policy does **not** block the connection
    /// itself. Without an origin check, any site a victim visits can open an
    /// authenticated WebSocket to your server using the victim's ambient
    /// credentials (cookies) — a Cross-Site WebSocket Hijacking (CSWSH) attack.
    /// Configure an allowlist (or [`check_origin`](Self::check_origin)) for any
    /// endpoint that relies on cookie/session authentication.
    ///
    /// Note that non-browser clients (e.g. native apps, `curl`) typically send no
    /// `Origin` header; with an allowlist they are rejected. Use
    /// [`check_origin`](Self::check_origin) if you need to allow a missing
    /// `Origin`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// WebSocketUpgrade::new()
    ///     .allowed_origins(&["https://app.example.com"])
    ///     .upgrade(req, res, |ws| async move { /* ... */ })
    ///     .await
    /// ```
    #[inline]
    #[must_use]
    pub fn allowed_origins(mut self, origins: &[&str]) -> Self {
        self.origin_check = Some(OriginCheck::Allowlist(
            origins.iter().map(|s| (*s).to_owned()).collect(),
        ));
        self
    }

    /// Only allow the upgrade when `predicate` returns `true` for the request's
    /// `Origin` header (passed as `Some(value)`, or `None` when the header is
    /// absent). A rejected request gets `403 Forbidden`.
    ///
    /// Use this for dynamic policies, e.g. matching a suffix, consulting a
    /// configured set, or explicitly allowing a missing `Origin`. See
    /// [`allowed_origins`](Self::allowed_origins) for the CSWSH rationale.
    ///
    /// # Example
    ///
    /// ```ignore
    /// WebSocketUpgrade::new()
    ///     .check_origin(|origin| {
    ///         origin.is_some_and(|o| o.ends_with(".example.com"))
    ///     })
    ///     .upgrade(req, res, |ws| async move { /* ... */ })
    ///     .await
    /// ```
    #[inline]
    #[must_use]
    pub fn check_origin(
        mut self,
        predicate: impl Fn(Option<&str>) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.origin_check = Some(OriginCheck::Predicate(Box::new(predicate)));
        self
    }

    /// The target minimum size of the write buffer to reach before writing the data
    /// to the underlying stream.
    /// The default value is 128 KiB.
    ///
    /// If set to `0` each message will be eagerly written to the underlying stream.
    /// It is often more optimal to allow them to buffer a little, hence the default value.
    #[inline]
    #[must_use]
    pub fn write_buffer_size(mut self, max: usize) -> Self {
        let config = self.config.get_or_insert_with(default_websocket_config);
        config.write_buffer_size = max;
        if config.max_write_buffer_size <= max {
            config.max_write_buffer_size = max.saturating_add(DEFAULT_MAX_WRITE_BUFFER_SIZE);
        }
        self
    }

    /// The max size of the write buffer in bytes. Setting this can provide backpressure
    /// in the case the write buffer is filling up due to write errors.
    /// The default value in Salvo is 4 MiB.
    ///
    /// **Note**: The write buffer only builds up past [`write_buffer_size`](Self::write_buffer_size)
    /// when writes to the underlying stream are failing. So the **write buffer can not
    /// fill up if you are not observing write errors even if not flushing**.
    ///
    /// Should always be at least [`write_buffer_size + 1 message`](Self::write_buffer_size)
    /// and probably a little more depending on error handling strategy.
    #[inline]
    #[must_use]
    pub fn max_write_buffer_size(mut self, max: usize) -> Self {
        self.config
            .get_or_insert_with(default_websocket_config)
            .max_write_buffer_size = max;
        self
    }

    /// The maximum size of a message. `None` means no size limit. The default value is 64 MiB
    /// which should be reasonably big for all normal use-cases but small enough to prevent
    /// memory eating by a malicious user.
    #[inline]
    #[must_use]
    pub fn max_message_size(mut self, max: usize) -> Self {
        self.config
            .get_or_insert_with(default_websocket_config)
            .max_message_size = Some(max);
        self
    }

    /// The maximum size of a single message frame. `None` means no size limit. The limit is for
    /// frame payload NOT including the frame header. The default value is 16 MiB which should
    /// be reasonably big for all normal use-cases but small enough to prevent memory eating
    /// by a malicious user.
    #[inline]
    #[must_use]
    pub fn max_frame_size(mut self, max: usize) -> Self {
        self.config
            .get_or_insert_with(default_websocket_config)
            .max_frame_size = Some(max);
        self
    }

    /// When set to `true`, the server will accept and handle unmasked frames
    /// from the client. According to the RFC 6455, the server must close the
    /// connection to the client in such cases, however it seems like there are
    /// some popular libraries that are sending unmasked frames, ignoring the RFC.
    /// By default this option is set to `false`, i.e. according to RFC 6455.
    #[inline]
    #[must_use]
    pub fn accept_unmasked_frames(mut self, accept: bool) -> Self {
        self.config
            .get_or_insert_with(default_websocket_config)
            .accept_unmasked_frames = accept;
        self
    }

    /// Upgrade websocket request.
    pub async fn upgrade<F, Fut>(
        &self,
        req: &mut Request,
        res: &mut Response,
        callback: F,
    ) -> Result<(), StatusError>
    where
        F: FnOnce(WebSocket) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        // RFC 6455 section 4.2.1 requires GET even when the surrounding
        // router intentionally matches requests of every method.
        if req.method() != Method::GET {
            return Err(StatusError::bad_request().brief("websocket handshake requires GET"));
        }
        if req.version() != salvo_core::http::Version::HTTP_11 {
            return Err(StatusError::bad_request().brief("websocket upgrade requires HTTP/1.1"));
        }
        let req_headers = req.headers();
        if req_headers.get_all(ORIGIN).iter().nth(1).is_some() {
            return Err(StatusError::bad_request().brief("multiple origin headers"));
        }
        for value in req_headers.get_all(SEC_WEBSOCKET_PROTOCOL) {
            let valid = value.to_str().is_ok_and(|list| {
                list.split(',').map(str::trim).filter(|s| !s.is_empty()).all(|s| {
                    // Subprotocols use the same HTTP token grammar as field names.
                    salvo_core::http::HeaderName::from_bytes(s.as_bytes()).is_ok()
                })
            });
            if !valid {
                return Err(StatusError::bad_request().brief("invalid websocket subprotocol"));
            }
        }
        let matched = req_headers
            .typed_get::<Connection>()
            .map(|conn| conn.contains(UPGRADE))
            .unwrap_or(false);
        if !matched {
            tracing::debug!("missing connection upgrade");
            return Err(StatusError::bad_request().brief("missing connection upgrade"));
        }
        // Per RFC 9110 §7.8, `Upgrade` is a comma-separated list of case-insensitive
        // protocol tokens that may span one or more header fields.
        let matched = req_headers
            .get_all(UPGRADE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("websocket"));
        if !matched {
            tracing::debug!("missing upgrade header or it is not websocket");
            return Err(StatusError::bad_request()
                .brief("missing upgrade header or it is not websocket"));
        }
        let mut versions = req_headers.get_all(SEC_WEBSOCKET_VERSION).iter();
        let Some(version_header) = versions.next() else {
            tracing::debug!("missing sec-websocket-version header");
            return Err(StatusError::bad_request().brief("missing sec-websocket-version header"));
        };
        if versions.next().is_some() {
            tracing::debug!("multiple sec-websocket-version headers");
            return Err(StatusError::bad_request().brief("multiple sec-websocket-version headers"));
        }
        if version_header
            .to_str()
            .ok()
            .map(str::trim)
            .is_none_or(|v| v != "13")
        {
            tracing::debug!("websocket version is not 13");
            res.add_header(SEC_WEBSOCKET_VERSION, "13", true)
                .expect("static version is valid");
            return Err(StatusError::upgrade_required().brief("websocket version is not 13"));
        }
        use base64::Engine as _;
        let mut keys = req_headers.get_all(SEC_WEBSOCKET_KEY).iter();
        let Some(first_key) = keys.next() else {
            return Err(StatusError::bad_request().brief("missing sec-websocket-key header"));
        };
        let key = first_key.to_str().ok()
            .and_then(|key| base64::engine::general_purpose::STANDARD.decode(key.trim_matches([' ', '\t'])).ok())
            .and_then(|key| <[u8; 16]>::try_from(key).ok());
        let Some(key) = key.filter(|_| keys.next().is_none()) else {
            return Err(StatusError::bad_request().brief("websocket requires one base64-encoded 16-byte key"));
        };
        let sec_ws_key = SecWebsocketKey::from(key);

        if let Some(check) = &self.origin_check {
            let origin = req_headers.get(ORIGIN).and_then(|v| v.to_str().ok());
            if !check.allows(origin) {
                tracing::debug!(?origin, "rejecting websocket upgrade: origin not allowed");
                return Err(StatusError::forbidden().brief("websocket origin not allowed"));
            }
        }

        if req.extensions().get::<OnUpgrade>().is_none() {
            return Err(StatusError::bad_request().brief("websocket upgrade state is missing"));
        }

        res.status_code(StatusCode::SWITCHING_PROTOCOLS);

        res.headers_mut().typed_insert(Connection::upgrade());
        res.headers_mut().typed_insert(Upgrade::websocket());
        res.headers_mut()
            .typed_insert(SecWebsocketAccept::from(sec_ws_key));

        // Negotiate subprotocol
        let selected: Option<&str> = if self.accept_any {
            // Tokens were validated before committing the upgrade.
            find_first_client_protocol(req_headers)
        } else {
            select_protocol(req_headers, &self.protocols)
        };
        if let Some(selected) = selected {
            match selected.parse() {
                Ok(value) => {
                    res.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, value);
                }
                Err(error) => {
                    tracing::debug!(
                        protocol = selected,
                        ?error,
                        "skipping Sec-WebSocket-Protocol response header because the negotiated protocol is not a valid header value"
                    );
                }
            }
        }

        if let Some(on_upgrade) = req.extensions_mut().remove::<OnUpgrade>() {
            // Now that the upgrade is certain, relax the transport idle/write-stall fuse
            // timers for the long-lived WebSocket tunnel, where quiet stretches are expected.
            // Doing this only after `OnUpgrade` is taken prevents a handshake that passes the
            // header checks but never upgrades from permanently disarming protection on the
            // shared keep-alive connection. No-op when the server runs without fuse protection.
            let conn_ctrl = req.conn_ctrl().cloned();
            if let Some(conn_ctrl) = &conn_ctrl {
                conn_ctrl.relax_timeouts();
            }
            let config = Some(self.config.unwrap_or_else(default_websocket_config));
            let task = async move {
                let socket = on_upgrade
                    .and_then(move |upgraded| {
                        tracing::debug!("websocket upgrade complete");
                        WebSocket::from_raw_socket(upgraded, protocol::Role::Server, config).map(Ok)
                    })
                    .await;
                match socket {
                    Ok(socket) => callback(socket).await,
                    Err(error) => {
                        // The client can drop the connection before the upgrade
                        // completes; that is a normal network condition, not a bug,
                        // so log it instead of panicking inside the spawned task.
                        tracing::debug!(?error, "websocket connection upgrade failed");
                    }
                }
            };
            if let Some(conn_ctrl) = conn_ctrl {
                conn_ctrl.spawn_upgrade(task);
            } else {
                tokio::spawn(task);
            }
            Ok(())
        } else {
            tracing::debug!("websocket cannot be upgraded because no upgrade state was present");
            Err(StatusError::bad_request()
                .brief("websocket cannot be upgraded because no upgrade state was present"))
        }
    }
}

/// A websocket `Stream` and `Sink`, provided to `ws` filters.
///
/// Ping messages sent from the client will be handled internally by replying with a Pong message.
/// Close messages need to be handled explicitly: usually by closing the `Sink` end of the
/// `WebSocket`.
pub struct WebSocket {
    inner: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
}

impl WebSocket {
    #[inline]
    pub(crate) async fn from_raw_socket(
        upgraded: hyper::upgrade::Upgraded,
        role: protocol::Role,
        config: Option<protocol::WebSocketConfig>,
    ) -> Self {
        WebSocketStream::from_raw_socket(TokioIo::new(upgraded), role, config)
            .map(|inner| Self { inner })
            .await
    }

    /// Receive another message.
    ///
    /// Returns `None` if the stream has closed.
    pub async fn recv(&mut self) -> Option<Result<Message, Error>> {
        self.next().await
    }

    /// Send a message.
    pub async fn send(&mut self, msg: Message) -> Result<(), Error> {
        self.inner.send(msg.inner).await.map_err(Error::other)
    }

    /// Gracefully close this websocket.
    #[inline]
    pub async fn close(mut self) -> Result<(), Error> {
        future::poll_fn(|cx| Pin::new(&mut self).poll_close(cx)).await
    }
}

impl Stream for WebSocket {
    type Item = Result<Message, Error>;

    #[inline]
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        match ready!(Pin::new(&mut self.inner).poll_next(cx)) {
            Some(Ok(item)) => Poll::Ready(Some(Ok(Message { inner: item }))),
            Some(Err(e)) => {
                tracing::debug!("websocket poll error: {}", e);
                Poll::Ready(Some(Err(Error::other(e))))
            }
            None => {
                tracing::debug!("websocket closed");
                Poll::Ready(None)
            }
        }
    }
}

impl Sink<Message> for WebSocket {
    type Error = Error;

    #[inline]
    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_ready(cx)
            .map_err(Error::other)
    }

    #[inline]
    fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        Pin::new(&mut self.inner)
            .start_send(item.inner)
            .map_err(Error::other)
    }

    #[inline]
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_flush(cx)
            .map_err(Error::other)
    }

    #[inline]
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_close(cx)
            .map_err(Error::other)
    }
}

impl Debug for WebSocket {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        f.debug_struct("WebSocket").finish()
    }
}

/// A WebSocket message.
///
/// This will likely become a `non-exhaustive` enum in the future, once that
/// language feature has stabilized.
#[derive(Eq, PartialEq, Clone)]
pub struct Message {
    inner: protocol::Message,
}

impl Message {
    /// Construct a new Text `Message`.
    #[inline]
    pub fn text<S: Into<Utf8Bytes>>(s: S) -> Self {
        Self {
            inner: protocol::Message::text(s),
        }
    }

    /// Construct a new Binary `Message`.
    #[inline]
    pub fn binary<V: Into<Bytes>>(v: V) -> Self {
        Self {
            inner: protocol::Message::binary(v),
        }
    }

    /// Construct a new Ping `Message`.
    #[inline]
    pub fn ping<V: Into<Bytes>>(v: V) -> Self {
        Self {
            inner: protocol::Message::Ping(v.into()),
        }
    }

    /// Construct a new Pong `Message`.
    #[inline]
    pub fn pong<V: Into<Bytes>>(v: V) -> Self {
        Self {
            inner: protocol::Message::Pong(v.into()),
        }
    }

    /// Construct the default Close `Message`.
    #[inline]
    pub fn close() -> Self {
        Self {
            inner: protocol::Message::Close(None),
        }
    }

    /// Construct a Close `Message` with a code and reason.
    #[inline]
    pub fn close_with(code: impl Into<u16>, reason: impl Into<Utf8Bytes>) -> Self {
        Self {
            inner: protocol::Message::Close(Some(CloseFrame {
                code: CloseCode::from(code.into()),
                reason: reason.into(),
            })),
        }
    }

    /// Returns true if this message is a Text message.
    #[inline]
    pub fn is_text(&self) -> bool {
        self.inner.is_text()
    }

    /// Returns true if this message is a Binary message.
    #[inline]
    pub fn is_binary(&self) -> bool {
        self.inner.is_binary()
    }

    /// Returns true if this message a is a Close message.
    #[inline]
    pub fn is_close(&self) -> bool {
        self.inner.is_close()
    }

    /// Returns true if this message is a Ping message.
    #[inline]
    pub fn is_ping(&self) -> bool {
        self.inner.is_ping()
    }

    /// Returns true if this message is a Pong message.
    #[inline]
    pub fn is_pong(&self) -> bool {
        self.inner.is_pong()
    }

    /// Try to get the close frame (close code and reason).
    #[inline]
    pub fn close_frame(&self) -> Option<(u16, &str)> {
        if let protocol::Message::Close(Some(ref close_frame)) = self.inner {
            Some((close_frame.code.into(), close_frame.reason.as_ref()))
        } else {
            None
        }
    }

    /// Try to get a reference to the string text, if this is a Text message.
    #[inline]
    pub fn as_str(&self) -> Result<&str, Error> {
        match &self.inner {
            protocol::Message::Text(s) => Ok(s.as_str()),
            _ => Err(Error::Other("not a text message".into())),
        }
    }

    /// Returns the bytes of this message, if the message can contain data.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.inner {
            protocol::Message::Text(s) => s.as_bytes(),
            protocol::Message::Binary(v)
            | protocol::Message::Ping(v)
            | protocol::Message::Pong(v) => v.as_ref(),
            protocol::Message::Close(_) => &[],
            protocol::Message::Frame(v) => v.payload(),
        }
    }
}

impl Debug for Message {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        fmt::Debug::fmt(&self.inner, f)
    }
}

#[allow(clippy::from_over_into)]
impl Into<Vec<u8>> for Message {
    #[inline]
    fn into(self) -> Vec<u8> {
        self.as_bytes().into()
    }
}

/// Find the first non-empty protocol token from the client's `Sec-WebSocket-Protocol` header(s).
///
/// Handles both comma-separated values in a single header and multiple headers.
fn find_first_client_protocol(req_headers: &salvo_core::http::HeaderMap) -> Option<&str> {
    for value in req_headers.get_all(SEC_WEBSOCKET_PROTOCOL) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for token in value.split(',').map(str::trim) {
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    None
}

/// Select the first protocol from the client's `Sec-WebSocket-Protocol` header(s) that also
/// appears in the server's supported `protocols` list.
///
/// Returns `None` if there is no overlap (per RFC 6455 §4.2.2, the server may proceed
/// without a subprotocol header in the response).
fn select_protocol<'a>(
    req_headers: &'a salvo_core::http::HeaderMap,
    protocols: &[String],
) -> Option<&'a str> {
    if protocols.is_empty() {
        return None;
    }
    for value in req_headers.get_all(SEC_WEBSOCKET_PROTOCOL) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for requested in value.split(',').map(str::trim) {
            if requested.is_empty() {
                continue;
            }
            if protocols.iter().any(|supported| supported == requested) {
                return Some(requested);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use salvo_core::conn::{Acceptor, Listener};
    use salvo_core::http::header::*;
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};
    use salvo_core::rt::tokio::TokioIo;

    use super::*;

    #[handler]
    async fn connect(req: &mut Request, res: &mut Response) -> Result<(), StatusError> {
        WebSocketUpgrade::new()
            .upgrade(req, res, |mut ws| async move {
                while let Some(msg) = ws.recv().await {
                    let Ok(msg) = msg else {
                        return;
                    };

                    if ws.send(msg).await.is_err() {
                        return;
                    }
                }
            })
            .await
    }

    #[handler]
    async fn connect_with_protocols(req: &mut Request, res: &mut Response) -> Result<(), StatusError> {
        WebSocketUpgrade::new()
            .protocols(&["chat.v1", "chat.v2"])
            .upgrade(req, res, |mut ws| async move {
                while let Some(msg) = ws.recv().await {
                    let Ok(msg) = msg else {
                        return;
                    };

                    if ws.send(msg).await.is_err() {
                        return;
                    }
                }
            })
            .await
    }

    #[handler]
    async fn connect_accept_any(req: &mut Request, res: &mut Response) -> Result<(), StatusError> {
        WebSocketUpgrade::new()
            .accept_any_protocol()
            .upgrade(req, res, |mut ws| async move {
                while let Some(msg) = ws.recv().await {
                    let Ok(msg) = msg else {
                        return;
                    };

                    if ws.send(msg).await.is_err() {
                        return;
                    }
                }
            })
            .await
    }

    #[handler]
    async fn connect_with_allowed_origins(
        req: &mut Request,
        res: &mut Response,
    ) -> Result<(), StatusError> {
        WebSocketUpgrade::new()
            .allowed_origins(&["https://allowed.example"])
            .upgrade(req, res, |_ws| async move {})
            .await
    }

    #[test]
    fn origin_check_allowlist_and_predicate() {
        let allow = OriginCheck::Allowlist(vec!["https://A.example".to_owned()]);
        assert!(allow.allows(Some("https://a.example"))); // case-insensitive
        assert!(!allow.allows(Some("https://evil.example")));
        assert!(!allow.allows(None)); // a missing Origin is rejected by an allowlist

        let pred = OriginCheck::Predicate(Box::new(|o| o.is_none() || o == Some("https://ok")));
        assert!(pred.allows(None));
        assert!(pred.allows(Some("https://ok")));
        assert!(!pred.allows(Some("https://no")));
    }

    #[tokio::test]
    async fn invalid_handshake_metadata_is_rejected_before_upgrade() {
        for (name, value, expected) in [
            ("origin", "https://other.example", "multiple origin headers"),
            ("sec-websocket-protocol", "one, bad token", "invalid websocket subprotocol"),
            ("sec-websocket-protocol", "a/b", "invalid websocket subprotocol"),
        ] {
            let mut req = TestClient::get("http://localhost/")
                .add_header(ORIGIN, "https://allowed.example", true)
                .add_header(name, value, false)
                .build();
            let error = WebSocketUpgrade::new().accept_any_protocol()
                .upgrade(&mut req, &mut Response::new(), |_| async {}).await.unwrap_err();
            assert_eq!(error.brief, expected);
        }
        let mut req = TestClient::get("http://localhost/").build();
        *req.version_mut() = salvo_core::http::Version::HTTP_10;
        let error = WebSocketUpgrade::new()
            .upgrade(&mut req, &mut Response::new(), |_| async {}).await.unwrap_err();
        assert_eq!(error.brief, "websocket upgrade requires HTTP/1.1");
    }

    #[tokio::test]
    async fn test_websocket_rejects_disallowed_origin() {
        let router = Router::new().goal(connect_with_allowed_origins);
        let mut response = TestClient::get("http://127.0.0.1:5801")
            .add_header(CONNECTION, "Upgrade", true)
            .add_header(UPGRADE, "websocket", true)
            .add_header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==", true)
            .add_header(SEC_WEBSOCKET_VERSION, "13", true)
            .add_header(ORIGIN, "https://evil.example", true)
            .send(router)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::FORBIDDEN));
        assert!(
            response
                .take_string()
                .await
                .unwrap()
                .contains("origin not allowed")
        );
    }

    #[tokio::test]
    async fn websocket_handshake_requires_get_over_http() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct ServerTask(tokio::task::JoinHandle<()>);
        impl Drop for ServerTask {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0].local_addr.clone().into_std().unwrap();
        // A goal deliberately matches every method, as in the module example.
        let _server = ServerTask(tokio::spawn(async move {
            Server::new(acceptor).serve(Router::new().goal(connect)).await;
        }));

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            for method in ["GET", "POST", "PUT", "DELETE", "HEAD", "OPTIONS", "CUSTOM"] {
                let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
                let request = format!(
                    "{method} / HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: 6D69KGBOr4Re+Nj6zx9aQA==\r\nSec-WebSocket-Version: 13\r\nContent-Length: 0\r\n\r\n"
                );
                socket.write_all(request.as_bytes()).await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(socket.read_u8().await.unwrap());
                    assert!(head.len() < 16_384);
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                if method == "GET" {
                    assert!(head.starts_with("http/1.1 101 "), "{head}");
                    assert!(head.contains("\r\nsec-websocket-accept:"), "{head}");
                } else {
                    assert!(head.starts_with("http/1.1 400 "), "{method}: {head}");
                    assert!(!head.contains("\r\nsec-websocket-accept:"), "{head}");
                    assert!(!head.contains("\r\nupgrade:"), "{head}");
                }
            }
        }).await.expect("WebSocket method validation timed out");
    }

    #[tokio::test]
    async fn test_websocket() {
        let router = Router::new().goal(connect);
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();

        tokio::spawn(async move {
            Server::new(acceptor).serve(router).await;
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::task::spawn(async move {
            if let Err(err) = conn.await {
                println!("Connection failed: {err:?}");
            }
        });

        // Fetch the url...
        let req = hyper::Request::builder()
            .uri(format!("http://{addr}"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();

        let res = sender.send_request(req).await.unwrap();

        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
    }

    #[tokio::test]
    async fn test_websocket_missing_connection_upgrade_returns_consistent_message() {
        let router = Router::new().goal(connect);

        let mut response = TestClient::get("http://127.0.0.1:5801")
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(
            response
                .take_string()
                .await
                .unwrap()
                .contains("missing connection upgrade")
        );
    }

    #[tokio::test]
    async fn test_websocket_missing_sec_websocket_key_returns_consistent_message() {
        let router = Router::new().goal(connect);

        let mut response = TestClient::get("http://127.0.0.1:5801")
            .add_header(UPGRADE, "websocket", true)
            .add_header(CONNECTION, "Upgrade", true)
            .add_header(SEC_WEBSOCKET_VERSION, "13", true)
            .send(router)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(
            response
                .take_string()
                .await
                .unwrap()
                .contains("missing sec-websocket-key header")
        );
    }

    #[tokio::test]
    async fn test_websocket_with_protocol_match() {
        let router = Router::new().goal(connect_with_protocols);
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();

        tokio::spawn(async move {
            Server::new(acceptor).serve(router).await;
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::task::spawn(async move {
            if let Err(err) = conn.await {
                println!("Connection failed: {err:?}");
            }
        });

        let req = hyper::Request::builder()
            .uri(format!("http://{addr}"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .header(SEC_WEBSOCKET_PROTOCOL, "chat.v2, chat.v1")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();

        let res = sender.send_request(req).await.unwrap();

        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        // Should select "chat.v2", the first supported protocol in the client's list
        assert_eq!(
            res.headers().get(SEC_WEBSOCKET_PROTOCOL),
            Some(&HeaderValue::from_static("chat.v2")),
        );
    }

    #[tokio::test]
    async fn test_websocket_with_protocol_no_match() {
        let router = Router::new().goal(connect_with_protocols);
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();

        tokio::spawn(async move {
            Server::new(acceptor).serve(router).await;
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::task::spawn(async move {
            if let Err(err) = conn.await {
                println!("Connection failed: {err:?}");
            }
        });

        let req = hyper::Request::builder()
            .uri(format!("http://{addr}"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .header(SEC_WEBSOCKET_PROTOCOL, "unknown-protocol")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();

        let res = sender.send_request(req).await.unwrap();

        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        // No overlap, so the response should not contain Sec-WebSocket-Protocol
        assert!(res.headers().get(SEC_WEBSOCKET_PROTOCOL).is_none());
    }

    #[tokio::test]
    async fn test_websocket_without_protocol() {
        let router = Router::new().goal(connect_with_protocols);
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();

        tokio::spawn(async move {
            Server::new(acceptor).serve(router).await;
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::task::spawn(async move {
            if let Err(err) = conn.await {
                println!("Connection failed: {err:?}");
            }
        });

        let req = hyper::Request::builder()
            .uri(format!("http://{addr}"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();

        let res = sender.send_request(req).await.unwrap();

        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        // Client did not send any protocol, so the response should not contain one
        assert!(res.headers().get(SEC_WEBSOCKET_PROTOCOL).is_none());
    }

    #[tokio::test]
    async fn test_websocket_accept_any_protocol() {
        let router = Router::new().goal(connect_accept_any);
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();

        tokio::spawn(async move {
            Server::new(acceptor).serve(router).await;
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::task::spawn(async move {
            if let Err(err) = conn.await {
                println!("Connection failed: {err:?}");
            }
        });

        let req = hyper::Request::builder()
            .uri(format!("http://{addr}"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .header(SEC_WEBSOCKET_PROTOCOL, "any-custom-protocol, fallback")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();

        let res = sender.send_request(req).await.unwrap();

        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        // accept_any should echo the first protocol from the client
        assert_eq!(
            res.headers().get(SEC_WEBSOCKET_PROTOCOL),
            Some(&HeaderValue::from_static("any-custom-protocol")),
        );
    }

    #[tokio::test]
    async fn test_websocket_accept_any_protocol_leading_comma() {
        let router = Router::new().goal(connect_accept_any);
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();

        tokio::spawn(async move {
            Server::new(acceptor).serve(router).await;
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();

        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::task::spawn(async move {
            if let Err(err) = conn.await {
                println!("Connection failed: {err:?}");
            }
        });

        let req = hyper::Request::builder()
            .uri(format!("http://{addr}"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .header(SEC_WEBSOCKET_PROTOCOL, ", chat.v1")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();

        let res = sender.send_request(req).await.unwrap();

        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        // Should skip the empty leading entry and select "chat.v1"
        assert_eq!(
            res.headers().get(SEC_WEBSOCKET_PROTOCOL),
            Some(&HeaderValue::from_static("chat.v1")),
        );
    }

    #[tokio::test]
    async fn test_websocket_multi_token_upgrade_and_version_negotiation_426() {
        let service = Service::new(Router::new().goal(connect));

        // Unsupported version returns 426 Upgrade Required + Sec-WebSocket-Version: 13 (RFC 6455 §4.4).
        let res = TestClient::get("http://127.0.0.1:5801")
            .add_header(CONNECTION, "keep-alive, Upgrade", true)
            .add_header(UPGRADE, "h2c, WebSocket", true)
            .add_header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==", true)
            .add_header(SEC_WEBSOCKET_VERSION, "8", true)
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::UPGRADE_REQUIRED));
        assert_eq!(
            res.headers().get(SEC_WEBSOCKET_VERSION),
            Some(&HeaderValue::from_static("13"))
        );

        // Multi-token Upgrade header passes Upgrade validation (reaching OnUpgrade check in TestClient).
        let mut res = TestClient::get("http://127.0.0.1:5801")
            .add_header(CONNECTION, "keep-alive, Upgrade", true)
            .add_header(UPGRADE, "h2c, WebSocket", true)
            .add_header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==", true)
            .add_header(SEC_WEBSOCKET_VERSION, "13", true)
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(
            res.take_string()
                .await
                .unwrap()
                .contains("websocket upgrade state is missing")
        );
    }

    #[test]
    fn test_default_websocket_config_bounds_max_write_buffer_size() {
        let cfg = super::default_websocket_config();
        assert_eq!(cfg.max_write_buffer_size, super::DEFAULT_MAX_WRITE_BUFFER_SIZE);

        let upgraded = WebSocketUpgrade::new().write_buffer_size(8 * 1024 * 1024);
        let custom_cfg = upgraded.config.unwrap();
        assert_eq!(custom_cfg.write_buffer_size, 8 * 1024 * 1024);
        assert!(custom_cfg.max_write_buffer_size > custom_cfg.write_buffer_size);
    }
}
