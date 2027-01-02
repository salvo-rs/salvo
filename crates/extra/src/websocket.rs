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

use std::collections::VecDeque;
use std::fmt::{self, Debug, Formatter};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use futures_util::sink::{Sink, SinkExt};
use futures_util::stream::{Stream, StreamExt};
use futures_util::{FutureExt, TryFutureExt, future};
use hyper::upgrade::OnUpgrade;
use salvo_core::http::header::{
    HOST, ORIGIN, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE,
};
use salvo_core::http::headers::{
    Connection, HeaderMapExt, SecWebsocketAccept, SecWebsocketKey, Upgrade,
};
use salvo_core::http::uri::{Authority, Uri};
use salvo_core::http::{Method, StatusCode, StatusError};
use salvo_core::rt::tokio::TokioIo;
use salvo_core::{Error, Request, Response};
use tokio::time::{Instant, Sleep};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::{CloseFrame, Utf8Bytes};
use tokio_tungstenite::tungstenite::protocol::{self, WebSocketConfig};

/// Default maximum WebSocket write buffer size (4 MiB) before applying backpressure / failing.
const DEFAULT_MAX_WRITE_BUFFER_SIZE: usize = 4 * 1024 * 1024;

/// Default maximum incoming reassembled WebSocket message size (8 MiB).
const DEFAULT_MAX_MESSAGE_SIZE: usize = 8 * 1024 * 1024;

/// Default maximum incoming single WebSocket frame payload size (2 MiB).
const DEFAULT_MAX_FRAME_SIZE: usize = 2 * 1024 * 1024;

/// Default maximum incoming message size for [`WebSocketUpgrade::browser_safe`] (4 MiB).
const BROWSER_SAFE_MAX_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

/// Default maximum incoming frame size for [`WebSocketUpgrade::browser_safe`] (1 MiB).
const BROWSER_SAFE_MAX_FRAME_SIZE: usize = 1024 * 1024;

/// Default inbound idle timeout for [`WebSocketUpgrade::browser_safe`] (60 seconds).
const BROWSER_SAFE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[inline]
fn default_websocket_config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    config.max_write_buffer_size = DEFAULT_MAX_WRITE_BUFFER_SIZE;
    config.max_message_size = Some(DEFAULT_MAX_MESSAGE_SIZE);
    config.max_frame_size = Some(DEFAULT_MAX_FRAME_SIZE);
    config
}

/// Minimum heartbeat timer granularity used when clamping zero durations so
/// timers never spin in a zero-delay loop.
const MIN_HEARTBEAT_DURATION: Duration = Duration::from_millis(1);

#[inline]
fn clamp_heartbeat_duration(duration: Duration) -> Duration {
    if duration.is_zero() {
        MIN_HEARTBEAT_DURATION
    } else {
        duration
    }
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
pub struct WebSocketUpgrade {
    config: Option<WebSocketConfig>,
    protocols: Vec<String>,
    accept_any: bool,
    origin_check: Option<OriginCheck>,
    ping_interval: Option<Duration>,
    pong_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
}

impl Debug for WebSocketUpgrade {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSocketUpgrade")
            .field("config", &self.config)
            .field("protocols", &self.protocols)
            .field("accept_any", &self.accept_any)
            .field("origin_check", &self.origin_check)
            .field("ping_interval", &self.ping_interval)
            .field("pong_timeout", &self.pong_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .finish()
    }
}

/// Policy for validating the `Origin` header of a WebSocket upgrade request.
enum OriginCheck {
    /// Exact, case-insensitive match against an allowlist; a missing `Origin` is rejected.
    Allowlist(Vec<String>),
    /// Require a single valid `http`/`https` `Origin` matching the request's scheme, host, and port.
    SameOrigin,
    /// Custom predicate over the optional `Origin` header value.
    Predicate(Box<dyn Fn(Option<&str>) -> bool + Send + Sync>),
}

impl Debug for OriginCheck {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Allowlist(list) => f.debug_tuple("Allowlist").field(list).finish(),
            Self::SameOrigin => f.write_str("SameOrigin"),
            Self::Predicate(_) => f.write_str("Predicate(..)"),
        }
    }
}

fn parse_strict_http_authority(raw: &str) -> Option<Authority> {
    if raw.is_empty()
        || raw.contains(['@', '/', '\\', '?', '#'])
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let authority = raw.parse::<Authority>().ok()?;
    let host = authority.host();
    if host.is_empty() {
        return None;
    }
    if host.starts_with('[')
        && !host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok())
    {
        return None;
    }
    let rest = &raw[host.len()..];
    if !rest.is_empty()
        && !rest.strip_prefix(':').is_some_and(|port| {
            !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && authority.port_u16().is_some()
        })
    {
        return None;
    }
    Some(authority)
}

fn request_matches_same_origin(origin: Option<&str>, req: &Request) -> bool {
    let Some(raw_origin) = origin else {
        return false;
    };
    if raw_origin.is_empty()
        || raw_origin
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let Some((raw_scheme, raw_authority)) = raw_origin.split_once("://") else {
        return false;
    };
    let origin_is_https = if raw_scheme.eq_ignore_ascii_case("https") {
        true
    } else if raw_scheme.eq_ignore_ascii_case("http") {
        false
    } else {
        return false;
    };
    // Ensure `Origin` carries only `scheme://host[:port]` without userinfo, path, query, or fragment.
    let Some(origin_auth) = parse_strict_http_authority(raw_authority) else {
        return false;
    };
    let Ok(origin_uri) = raw_origin.parse::<Uri>() else {
        return false;
    };
    if origin_uri.scheme().is_none() || origin_uri.authority().is_none() {
        return false;
    }

    let req_is_https = match req.scheme().as_str() {
        s if s.eq_ignore_ascii_case("https") => true,
        s if s.eq_ignore_ascii_case("http") => false,
        _ => return false,
    };
    if origin_is_https != req_is_https {
        return false;
    }

    let mut host_headers = req.headers().get_all(HOST).iter();
    let target_auth = if let Some(first_host) = host_headers.next() {
        if host_headers.next().is_some() {
            return false;
        }
        let Ok(host_str) = first_host.to_str() else {
            return false;
        };
        let Some(parsed) = parse_strict_http_authority(host_str) else {
            return false;
        };
        parsed
    } else if let Some(uri_auth) = req.uri().authority() {
        let Some(parsed) = parse_strict_http_authority(uri_auth.as_str()) else {
            return false;
        };
        parsed
    } else {
        return false;
    };

    let origin_port = origin_auth
        .port_u16()
        .unwrap_or(if origin_is_https { 443 } else { 80 });
    let target_port = target_auth
        .port_u16()
        .unwrap_or(if req_is_https { 443 } else { 80 });

    origin_auth.host().eq_ignore_ascii_case(target_auth.host()) && origin_port == target_port
}

impl OriginCheck {
    #[cfg(test)]
    fn allows(&self, origin: Option<&str>) -> bool {
        self.allows_request(origin, &Request::default())
    }

    fn allows_request(&self, origin: Option<&str>, req: &Request) -> bool {
        match self {
            Self::Allowlist(list) => {
                origin.is_some_and(|o| list.iter().any(|allowed| allowed.eq_ignore_ascii_case(o)))
            }
            Self::SameOrigin => request_matches_same_origin(origin, req),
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
            ping_interval: None,
            pong_timeout: None,
            idle_timeout: None,
        }
    }

    /// Creates a hardened `WebSocketUpgrade` preset recommended for browser-facing and
    /// cookie/session-authenticated endpoints:
    ///
    /// - [`Self::require_same_origin`] to block Cross-Site WebSocket Hijacking (CSWSH)
    /// - [`Self::idle_timeout`] set to `60s` so abandoned post-upgrade sockets are reclaimed
    /// - [`Self::max_message_size`] bounded to `4 MiB` and [`Self::max_frame_size`] to `1 MiB`
    /// - Outbound `max_write_buffer_size` bounded to `4 MiB`
    ///
    /// Any setting can be customized afterwards (e.g. `.allowed_origins(&["https://app.example"])`
    /// or `.idle_timeout(Duration::from_secs(120))`).
    #[inline]
    #[must_use]
    pub fn browser_safe() -> Self {
        Self::new()
            .require_same_origin()
            .idle_timeout(BROWSER_SAFE_IDLE_TIMEOUT)
            .max_message_size(BROWSER_SAFE_MAX_MESSAGE_SIZE)
            .max_frame_size(BROWSER_SAFE_MAX_FRAME_SIZE)
    }

    /// Creates a new `WebSocketUpgrade` with config.
    ///
    /// If `config.max_write_buffer_size` is left at `tungstenite`'s unbounded default
    /// (`usize::MAX`), Salvo clamps it to a finite backpressure bound (`4 MiB`, or
    /// `write_buffer_size + 4 MiB` when `write_buffer_size >= 4 MiB`) so stalled peers
    /// cannot cause unbounded outbound buffer growth. Call
    /// [`Self::max_write_buffer_size`] to configure a larger explicit finite limit (e.g.
    /// `64 * 1024 * 1024`), or [`Self::with_unbounded_write_buffer`] if unbounded
    /// buffering is explicitly required.
    #[inline]
    #[must_use]
    pub fn with_config(mut config: WebSocketConfig) -> Self {
        if config.max_write_buffer_size == usize::MAX {
            config.max_write_buffer_size =
                if config.write_buffer_size < DEFAULT_MAX_WRITE_BUFFER_SIZE {
                    DEFAULT_MAX_WRITE_BUFFER_SIZE
                } else {
                    config
                        .write_buffer_size
                        .saturating_add(DEFAULT_MAX_WRITE_BUFFER_SIZE)
                };
        }
        Self {
            config: Some(config),
            protocols: Vec::new(),
            accept_any: false,
            origin_check: None,
            ping_interval: None,
            pong_timeout: None,
            idle_timeout: None,
        }
    }

    /// Explicitly disable the outbound write-buffer backpressure limit (`usize::MAX`).
    ///
    /// # Security Warning
    ///
    /// Disabling write-buffer bounds allows stalled or slow clients to accumulate
    /// unbounded queued frames in server memory. Prefer setting a large finite cap via
    /// [`Self::max_write_buffer_size`] (such as `64 * 1024 * 1024`) instead.
    #[inline]
    #[must_use]
    pub fn with_unbounded_write_buffer(mut self) -> Self {
        self.config
            .get_or_insert_with(default_websocket_config)
            .max_write_buffer_size = usize::MAX;
        self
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

    /// Require a single `Origin` header whose scheme (`http` or `https`), host, and
    /// effective port strictly match [`Request::scheme`] and the request's validated
    /// `Host` header (or URI authority).
    ///
    /// Applications behind a TLS-terminating HTTP reverse proxy should place
    /// `salvo_extra::trusted_proxies::TrustedProxies` before the route (so
    /// [`Request::scheme`] is updated to `https` for validated proxy hops) or
    /// configure an explicit origin allowlist via [`Self::allowed_origins`].
    ///
    /// Missing, malformed, scheme-mismatched, or cross-origin `Origin` headers are
    /// rejected with `403 Forbidden`, preventing Cross-Site WebSocket Hijacking
    /// (CSWSH) from third-party web pages.
    #[inline]
    #[must_use]
    pub fn require_same_origin(mut self) -> Self {
        self.origin_check = Some(OriginCheck::SameOrigin);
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

    /// The maximum size of an incoming message. `None` means no size limit. Salvo defaults
    /// this to `8 MiB` (`4 MiB` in [`Self::browser_safe`]) to bound per-connection message
    /// reassembly memory; pass a larger value (or `None`) for large binary transfers.
    ///
    /// Accepts either `Option<usize>` (e.g. `Some(64 * 1024)` or `None`) or `usize`
    /// while preserving Salvo's bounded `max_write_buffer_size` default (`4 MiB`).
    #[inline]
    #[must_use]
    pub fn max_message_size(mut self, max_size: impl Into<Option<usize>>) -> Self {
        self.config
            .get_or_insert_with(default_websocket_config)
            .max_message_size = max_size.into();
        self
    }

    /// The maximum size of a single incoming message frame. `None` means no size limit.
    /// The limit applies to frame payload excluding the frame header. Salvo defaults this
    /// to `2 MiB` (`1 MiB` in [`Self::browser_safe`]).
    ///
    /// Accepts either `Option<usize>` (e.g. `Some(16 * 1024)` or `None`) or `usize`
    /// while preserving Salvo's bounded `max_write_buffer_size` default (`4 MiB`).
    #[inline]
    #[must_use]
    pub fn max_frame_size(mut self, max_size: impl Into<Option<usize>>) -> Self {
        self.config
            .get_or_insert_with(default_websocket_config)
            .max_frame_size = max_size.into();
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

    /// Configures automatic periodic WebSocket `Ping` frames sent by the server.
    ///
    /// When set, [`WebSocket`] sends an empty `Ping` frame whenever `interval`
    /// elapses while the stream or sink is being polled. Pair with
    /// [`pong_timeout`](Self::pong_timeout) to detect and reclaim dead / half-open
    /// connections across NATs and load balancers.
    ///
    /// A zero duration is clamped to `1ms` rather than panicking.
    #[inline]
    #[must_use]
    pub fn ping_interval(mut self, interval: Duration) -> Self {
        self.ping_interval = Some(clamp_heartbeat_duration(interval));
        self
    }

    /// Configures the maximum duration to wait for a `Pong` (or any inbound frame)
    /// after sending a heartbeat `Ping` before closing and terminating the
    /// connection with a [`std::io::ErrorKind::TimedOut`] error.
    ///
    /// If [`ping_interval`](Self::ping_interval) is not explicitly configured, a
    /// probe `Ping` is automatically scheduled halfway through `timeout` so live
    /// idle peers reply with `Pong` and remain connected while silent dead peers
    /// time out after `timeout`.
    ///
    /// A zero duration is clamped to `1ms` rather than panicking.
    #[inline]
    #[must_use]
    pub fn pong_timeout(mut self, timeout: Duration) -> Self {
        self.pong_timeout = Some(clamp_heartbeat_duration(timeout));
        self
    }

    /// Configures an inbound idle timeout for the upgraded [`WebSocket`].
    ///
    /// Because [`WebSocketUpgrade::upgrade`] relaxes the HTTP transport's connection
    /// idle timeout after switching protocols, upgraded sockets otherwise remain open
    /// indefinitely if a peer stops sending frames. When a non-zero `timeout` is
    /// configured, [`WebSocket::recv`] (and [`Stream::poll_next`]) enforces an idle
    /// deadline that is reset whenever an inbound frame arrives on the socket (ignoring
    /// heartbeat `Pong` replies when [`ping_interval`](Self::ping_interval) /
    /// [`pong_timeout`](Self::pong_timeout) is also active). If no frame arrives within
    /// `timeout`, the socket initiates close and yields an
    /// [`std::io::ErrorKind::TimedOut`] error followed by `None`.
    ///
    /// Passing [`Duration::ZERO`] disables the idle timeout.
    #[inline]
    #[must_use]
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = (!timeout.is_zero()).then_some(timeout);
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
            if !check.allows_request(origin, req) {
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
            let ping_interval = self.ping_interval;
            let pong_timeout = self.pong_timeout;
            let idle_timeout = self.idle_timeout;
            let task = async move {
                let socket = on_upgrade
                    .and_then(move |upgraded| {
                        tracing::debug!("websocket upgrade complete");
                        WebSocket::from_raw_socket_with_options(
                            upgraded,
                            protocol::Role::Server,
                            config,
                            ping_interval,
                            pong_timeout,
                            idle_timeout,
                        )
                        .map(Ok)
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

struct HeartbeatState {
    ping_interval: Duration,
    pong_timeout: Option<Duration>,
    ping_timer: Pin<Box<Sleep>>,
    pong_deadline: Option<Pin<Box<Sleep>>>,
    pending_ping: bool,
    need_flush: bool,
    closed_after_timeout: bool,
}

impl HeartbeatState {
    fn new(ping_interval: Option<Duration>, pong_timeout: Option<Duration>) -> Option<Self> {
        let (effective_ping, effective_pong) = match (ping_interval, pong_timeout) {
            (None, None) => return None,
            (Some(pi), pt) => (
                clamp_heartbeat_duration(pi),
                pt.map(clamp_heartbeat_duration),
            ),
            (None, Some(pt)) => {
                let pt = clamp_heartbeat_duration(pt);
                let half = clamp_heartbeat_duration(pt / 2);
                let rem = clamp_heartbeat_duration(pt.saturating_sub(half));
                (half, Some(rem))
            }
        };

        Some(Self {
            ping_interval: effective_ping,
            pong_timeout: effective_pong,
            ping_timer: Box::pin(tokio::time::sleep(effective_ping)),
            pong_deadline: None,
            pending_ping: false,
            need_flush: false,
            closed_after_timeout: false,
        })
    }

    #[inline]
    fn on_inbound_activity(&mut self) {
        self.pong_deadline = None;
    }
}

#[inline]
fn heartbeat_timeout_error() -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "websocket heartbeat pong timeout",
    ))
}

struct IdleTimeoutState {
    timeout: Duration,
    sleep: Pin<Box<Sleep>>,
    timed_out: bool,
}

impl IdleTimeoutState {
    #[inline]
    fn new(timeout: Option<Duration>) -> Option<Self> {
        let timeout = timeout.filter(|d| !d.is_zero())?;
        Some(Self {
            timeout,
            sleep: Box::pin(tokio::time::sleep(timeout)),
            timed_out: false,
        })
    }

    #[inline]
    fn reset(&mut self) {
        self.sleep.as_mut().reset(Instant::now() + self.timeout);
    }
}

#[inline]
fn idle_timeout_error() -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "websocket idle timeout",
    ))
}

#[inline]
fn inbound_buffer_full_error() -> Error {
    Error::other("websocket inbound buffer full")
}

const WS_OPCODE_PONG: u8 = 0x0a;

#[derive(Debug)]
enum FrameScanPhase {
    Header,
    Payload { opcode: u8, remaining: u64 },
}

/// Passive RFC 6455 wire-frame boundary observer that detects completed non-`Pong`
/// inbound frames (including non-final data fragments that `WebSocketStream::poll_next`
/// buffers internally while returning `Poll::Pending`) without copying or buffering payload
/// data.
#[derive(Debug)]
struct InboundFrameTracker {
    header_buf: [u8; 14],
    header_len: usize,
    phase: FrameScanPhase,
    saw_non_pong_frame: bool,
}

impl Default for InboundFrameTracker {
    fn default() -> Self {
        Self {
            header_buf: [0; 14],
            header_len: 0,
            phase: FrameScanPhase::Header,
            saw_non_pong_frame: false,
        }
    }
}

impl InboundFrameTracker {
    #[inline]
    fn take_non_pong_frame_activity(&mut self) -> bool {
        std::mem::replace(&mut self.saw_non_pong_frame, false)
    }

    fn observe_bytes(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            match self.phase {
                FrameScanPhase::Header => {
                    if self.header_len < 2 {
                        let take = (2 - self.header_len).min(bytes.len());
                        self.header_buf[self.header_len..self.header_len + take]
                            .copy_from_slice(&bytes[..take]);
                        self.header_len += take;
                        bytes = &bytes[take..];
                        if self.header_len < 2 {
                            return;
                        }
                    }

                    let b1 = self.header_buf[1];
                    let masked = (b1 & 0x80) != 0;
                    let len7 = b1 & 0x7f;
                    let ext_len = match len7 {
                        126 => 2,
                        127 => 8,
                        _ => 0,
                    };
                    let needed = 2 + ext_len + if masked { 4 } else { 0 };
                    if self.header_len < needed {
                        let take = (needed - self.header_len).min(bytes.len());
                        self.header_buf[self.header_len..self.header_len + take]
                            .copy_from_slice(&bytes[..take]);
                        self.header_len += take;
                        bytes = &bytes[take..];
                        if self.header_len < needed {
                            return;
                        }
                    }

                    let opcode = self.header_buf[0] & 0x0f;
                    let payload_len = match len7 {
                        126 => u64::from(u16::from_be_bytes([
                            self.header_buf[2],
                            self.header_buf[3],
                        ])),
                        127 => u64::from_be_bytes([
                            self.header_buf[2],
                            self.header_buf[3],
                            self.header_buf[4],
                            self.header_buf[5],
                            self.header_buf[6],
                            self.header_buf[7],
                            self.header_buf[8],
                            self.header_buf[9],
                        ]),
                        n => u64::from(n),
                    };
                    self.header_len = 0;
                    if payload_len == 0 {
                        if opcode != WS_OPCODE_PONG {
                            self.saw_non_pong_frame = true;
                        }
                    } else {
                        self.phase = FrameScanPhase::Payload {
                            opcode,
                            remaining: payload_len,
                        };
                    }
                }
                FrameScanPhase::Payload {
                    opcode,
                    mut remaining,
                } => {
                    let take = (bytes.len() as u64).min(remaining);
                    bytes = &bytes[take as usize..];
                    remaining -= take;
                    if remaining == 0 {
                        if opcode != WS_OPCODE_PONG {
                            self.saw_non_pong_frame = true;
                        }
                        self.phase = FrameScanPhase::Header;
                    } else {
                        self.phase = FrameScanPhase::Payload { opcode, remaining };
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
struct FrameActivityIo<S> {
    inner: S,
    tracker: InboundFrameTracker,
}

impl<S> FrameActivityIo<S> {
    #[inline]
    fn new(inner: S) -> Self {
        Self {
            inner,
            tracker: InboundFrameTracker::default(),
        }
    }

    #[inline]
    fn take_non_pong_frame_activity(&mut self) -> bool {
        self.tracker.take_non_pong_frame_activity()
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for FrameActivityIo<S> {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let this = &mut *self;
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if matches!(poll, Poll::Ready(Ok(()))) {
            let filled = buf.filled();
            if filled.len() > before {
                this.tracker.observe_bytes(&filled[before..]);
            }
        }
        poll
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for FrameActivityIo<S> {
    #[inline]
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    #[inline]
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    #[inline]
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    #[inline]
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Maximum number of unread inbound data/close messages buffered while `Sink`
/// operations opportunistically drain the socket to process heartbeat frames.
const MAX_BUFFERED_INBOUND_MESSAGES: usize = 1024;

/// Maximum total payload bytes of unread inbound messages buffered during
/// `Sink`-driven heartbeat polling (1 MiB).
const MAX_BUFFERED_INBOUND_BYTES: usize = 1024 * 1024;

/// Maximum number of inbound frames drained per `Sink` poll call so a chatty
/// peer cannot starve the async executor in a single poll turn.
const SINK_INBOUND_POLL_BUDGET: usize = 64;

struct DualWaker(Waker, Waker);

impl Wake for DualWaker {
    fn wake(self: Arc<Self>) {
        self.0.wake_by_ref();
        self.1.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.wake_by_ref();
        self.1.wake_by_ref();
    }
}

#[inline]
fn combine_wakers(primary: &Waker, secondary: Option<&Waker>) -> Option<Waker> {
    secondary
        .filter(|other| !other.will_wake(primary))
        .map(|other| Waker::from(Arc::new(DualWaker(primary.clone(), other.clone()))))
}

#[derive(Default)]
struct InboundQueue {
    items: VecDeque<Result<Message, Error>>,
    buffered_bytes: usize,
    closed: bool,
    overflowed: bool,
    recv_waker: Option<Waker>,
    send_waker: Option<Waker>,
}

impl InboundQueue {
    #[inline]
    fn pop_front(&mut self) -> Option<Result<Message, Error>> {
        let item = self.items.pop_front()?;
        if let Ok(ref msg) = item {
            self.buffered_bytes = self.buffered_bytes.saturating_sub(msg.as_bytes().len());
        }
        Some(item)
    }

    #[inline]
    fn try_push_message(&mut self, msg: Message) -> bool {
        let msg_bytes = msg.as_bytes().len();
        if self.items.len() >= MAX_BUFFERED_INBOUND_MESSAGES
            || self.buffered_bytes.saturating_add(msg_bytes) > MAX_BUFFERED_INBOUND_BYTES
        {
            self.items.push_back(Err(inbound_buffer_full_error()));
            self.closed = true;
            self.overflowed = true;
            return false;
        }
        self.buffered_bytes += msg_bytes;
        self.items.push_back(Ok(msg));
        true
    }

    #[inline]
    fn push_error(&mut self, err: Error) {
        self.items.push_back(Err(err));
        self.closed = true;
    }

    #[inline]
    fn register_recv_waker(&mut self, waker: &Waker) {
        match &mut self.recv_waker {
            Some(existing) if existing.will_wake(waker) => {}
            slot => *slot = Some(waker.clone()),
        }
    }

    #[inline]
    fn clear_recv_waker(&mut self) {
        self.recv_waker = None;
    }

    #[inline]
    fn wake_recv(&mut self) {
        if let Some(waker) = self.recv_waker.take() {
            waker.wake();
        }
    }

    #[inline]
    fn register_send_waker(&mut self, waker: &Waker) {
        match &mut self.send_waker {
            Some(existing) if existing.will_wake(waker) => {}
            slot => *slot = Some(waker.clone()),
        }
    }

    #[inline]
    fn clear_send_waker(&mut self) {
        self.send_waker = None;
    }

    #[inline]
    fn wake_send(&mut self) {
        if let Some(waker) = self.send_waker.take() {
            waker.wake();
        }
    }
}

/// A websocket `Stream` and `Sink`, provided to `ws` filters.
///
/// Ping messages sent from the client will be handled internally by replying with a Pong message.
/// Close messages need to be handled explicitly: usually by closing the `Sink` end of the
/// `WebSocket`.
pub struct WebSocket {
    inner: WebSocketStream<FrameActivityIo<TokioIo<hyper::upgrade::Upgraded>>>,
    heartbeat: Option<HeartbeatState>,
    idle_timeout: Option<IdleTimeoutState>,
    buffered_inbound: InboundQueue,
}

impl WebSocket {
    #[inline]
    #[allow(dead_code)]
    pub(crate) async fn from_raw_socket(
        upgraded: hyper::upgrade::Upgraded,
        role: protocol::Role,
        config: Option<protocol::WebSocketConfig>,
    ) -> Self {
        Self::from_raw_socket_with_options(upgraded, role, config, None, None, None).await
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) async fn from_raw_socket_with_heartbeat(
        upgraded: hyper::upgrade::Upgraded,
        role: protocol::Role,
        config: Option<protocol::WebSocketConfig>,
        ping_interval: Option<Duration>,
        pong_timeout: Option<Duration>,
    ) -> Self {
        Self::from_raw_socket_with_options(
            upgraded,
            role,
            config,
            ping_interval,
            pong_timeout,
            None,
        )
        .await
    }

    #[inline]
    pub(crate) async fn from_raw_socket_with_options(
        upgraded: hyper::upgrade::Upgraded,
        role: protocol::Role,
        config: Option<protocol::WebSocketConfig>,
        ping_interval: Option<Duration>,
        pong_timeout: Option<Duration>,
        idle_timeout: Option<Duration>,
    ) -> Self {
        let heartbeat = HeartbeatState::new(ping_interval, pong_timeout);
        let idle_timeout = IdleTimeoutState::new(idle_timeout);
        WebSocketStream::from_raw_socket(
            FrameActivityIo::new(TokioIo::new(upgraded)),
            role,
            config,
        )
        .map(|inner| Self {
            inner,
            heartbeat,
            idle_timeout,
            buffered_inbound: InboundQueue::default(),
        })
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
        SinkExt::send(self, msg).await
    }

    /// Gracefully close this websocket.
    #[inline]
    pub async fn close(mut self) -> Result<(), Error> {
        future::poll_fn(|cx| Pin::new(&mut self).poll_close(cx)).await
    }

    /// Opportunistically polls the inbound half during `Sink` operations so
    /// incoming `Pong` frames reset heartbeat liveness even in send-only tasks,
    /// while preserving unread application data frames in a bounded FIFO queue
    /// for subsequent `recv()` calls.
    fn poll_inbound_for_sink(&mut self, cx: &mut Context<'_>) {
        if self
            .heartbeat
            .as_ref()
            .is_none_or(|hb| hb.closed_after_timeout)
            || self
                .idle_timeout
                .as_ref()
                .is_some_and(|idle| idle.timed_out)
            || self.buffered_inbound.closed
        {
            return;
        }
        // Preserve any parked `Stream` task's wakeup registration on the underlying
        // transport if `inner.poll_next` returns `Poll::Pending`, while also waking
        // the `Sink` task when heartbeat frames arrive.
        let combined_waker = combine_wakers(cx.waker(), self.buffered_inbound.recv_waker.as_ref());

        for _ in 0..SINK_INBOUND_POLL_BUDGET {
            let poll_res = if self.buffered_inbound.recv_waker.is_some()
                && let Some(ref combined) = combined_waker
            {
                let mut read_cx = Context::from_waker(combined);
                Pin::new(&mut self.inner).poll_next(&mut read_cx)
            } else {
                Pin::new(&mut self.inner).poll_next(cx)
            };
            match poll_res {
                Poll::Ready(Some(Ok(item))) => {
                    let saw_non_pong_frame = self.inner.get_mut().take_non_pong_frame_activity();
                    if let Some(hb) = &mut self.heartbeat {
                        hb.on_inbound_activity();
                        if item.is_ping() || item.is_close() {
                            // Ensure tungstenite's auto-queued Pong/Close reply is flushed even
                            // while the application is paused between outbound sends.
                            hb.need_flush = true;
                        }
                    }
                    if (!item.is_pong() || saw_non_pong_frame)
                        && let Some(idle) = &mut self.idle_timeout
                    {
                        idle.reset();
                        if item.is_ping() || item.is_pong() {
                            // Re-register any parked receiver waker on the newly reset timer.
                            if let Some(ref recv_waker) = self.buffered_inbound.recv_waker {
                                let mut recv_cx = Context::from_waker(recv_waker);
                                let _ = idle.sleep.as_mut().poll(&mut recv_cx);
                            }
                        }
                    }
                    if item.is_pong() || item.is_ping() {
                        continue;
                    }
                    let msg = Message { inner: item };
                    let pushed = self.buffered_inbound.try_push_message(msg);
                    self.buffered_inbound.wake_recv();
                    if !pushed {
                        tracing::debug!(
                            "websocket inbound buffer limit exceeded during sink heartbeat polling; closing connection"
                        );
                        if let Some(hb) = &mut self.heartbeat {
                            hb.pong_deadline = None;
                            hb.pending_ping = false;
                            hb.need_flush = false;
                        }
                        if Pin::new(&mut self.inner).poll_ready(cx).is_ready() {
                            let _ = Pin::new(&mut self.inner).start_send(protocol::Message::Close(
                                Some(CloseFrame {
                                    code: CloseCode::Policy,
                                    reason: Utf8Bytes::from_static("inbound buffer full"),
                                }),
                            ));
                        }
                        let _ = Pin::new(&mut self.inner).poll_close(cx);
                        return;
                    }
                }
                Poll::Ready(Some(Err(e))) => {
                    let _ = self.inner.get_mut().take_non_pong_frame_activity();
                    self.buffered_inbound.push_error(Error::other(e));
                    self.buffered_inbound.wake_recv();
                    return;
                }
                Poll::Ready(None) => {
                    let _ = self.inner.get_mut().take_non_pong_frame_activity();
                    self.buffered_inbound.closed = true;
                    self.buffered_inbound.wake_recv();
                    return;
                }
                Poll::Pending => {
                    if self.inner.get_mut().take_non_pong_frame_activity() {
                        if let Some(hb) = &mut self.heartbeat {
                            hb.on_inbound_activity();
                        }
                        if let Some(idle) = &mut self.idle_timeout {
                            idle.reset();
                            if let Some(ref recv_waker) = self.buffered_inbound.recv_waker {
                                let mut recv_cx = Context::from_waker(recv_waker);
                                let _ = idle.sleep.as_mut().poll(&mut recv_cx);
                            }
                        }
                    }
                    return;
                }
            }
        }
        cx.waker().wake_by_ref();
    }

    /// Advances periodic `Ping` emission and `Pong` liveness deadline checks.
    ///
    /// When the socket is split across separate send and receive tasks, `peer_waker`
    /// preserves the opposite half's timer/transport wakeup registration so an idle
    /// sender cannot steal `ping_timer` or `pong_deadline` notifications from a
    /// parked receiver (or vice versa).
    fn drive_heartbeat(&mut self, cx: &Context<'_>, peer_waker: Option<Waker>) -> Result<(), Error> {
        let Some(hb) = &mut self.heartbeat else {
            return Ok(());
        };
        if hb.closed_after_timeout {
            return Err(heartbeat_timeout_error());
        }

        let combined = combine_wakers(cx.waker(), peer_waker.as_ref());
        let mut dual_cx = Context::from_waker(combined.as_ref().unwrap_or_else(|| cx.waker()));
        let hb_cx = &mut dual_cx;

        // 1. Check whether an outstanding pong deadline has expired.
        let expired = hb
            .pong_deadline
            .as_mut()
            .is_some_and(|deadline| deadline.as_mut().poll(hb_cx).is_ready());
        if expired {
            tracing::debug!("websocket heartbeat pong timeout elapsed; closing connection");
            hb.pong_deadline = None;
            hb.pending_ping = false;
            hb.need_flush = false;
            hb.closed_after_timeout = true;
            self.buffered_inbound.wake_recv();
            self.buffered_inbound.wake_send();

            if Pin::new(&mut self.inner).poll_ready(hb_cx).is_ready() {
                let _ = Pin::new(&mut self.inner).start_send(protocol::Message::Close(Some(
                    CloseFrame {
                        code: CloseCode::Away,
                        reason: Utf8Bytes::from_static("heartbeat pong timeout"),
                    },
                )));
            }
            let _ = Pin::new(&mut self.inner).poll_close(hb_cx);
            return Err(heartbeat_timeout_error());
        }

        // 2. Check whether it is time to schedule an outbound Ping frame.
        if hb.ping_timer.as_mut().poll(hb_cx).is_ready() {
            hb.pending_ping = true;
            hb.ping_timer
                .as_mut()
                .reset(Instant::now() + hb.ping_interval);
            // Register the waker for the newly reset sleep deadline.
            let _ = hb.ping_timer.as_mut().poll(hb_cx);
        }

        // 3. Queue the pending Ping frame if the underlying Sink is ready.
        if hb.pending_ping {
            match Pin::new(&mut self.inner).poll_ready(hb_cx) {
                Poll::Ready(Ok(())) => {
                    Pin::new(&mut self.inner)
                        .start_send(protocol::Message::Ping(Bytes::new()))
                        .map_err(Error::other)?;
                    hb.pending_ping = false;
                    hb.need_flush = true;

                    if let Some(timeout) = hb.pong_timeout
                        && hb.pong_deadline.is_none()
                    {
                        let mut deadline = Box::pin(tokio::time::sleep(timeout));
                        // Register the waker immediately so an idle connection wakes on expiry.
                        let _ = deadline.as_mut().poll(hb_cx);
                        hb.pong_deadline = Some(deadline);
                    }
                }
                Poll::Ready(Err(e)) => return Err(Error::other(e)),
                Poll::Pending => {}
            }
        }

        // 4. Flush any queued Ping frame onto the underlying transport.
        if hb.need_flush {
            match Pin::new(&mut self.inner).poll_flush(hb_cx) {
                Poll::Ready(Ok(())) => {
                    hb.need_flush = false;
                }
                Poll::Ready(Err(e)) => {
                    hb.need_flush = false;
                    return Err(Error::other(e));
                }
                Poll::Pending => {}
            }
        }

        Ok(())
    }

    fn check_and_trigger_idle_timeout(&mut self, cx: &mut Context<'_>) -> Option<Error> {
        let elapsed = self
            .idle_timeout
            .as_mut()
            .is_some_and(|idle| idle.sleep.as_mut().poll(cx).is_ready());
        if !elapsed {
            return None;
        }
        tracing::debug!("websocket idle timeout elapsed; closing connection");
        if let Some(idle) = &mut self.idle_timeout {
            idle.timed_out = true;
        }
        self.buffered_inbound.closed = true;
        self.buffered_inbound.clear_recv_waker();
        self.buffered_inbound.wake_send();
        if let Some(hb) = &mut self.heartbeat {
            hb.pong_deadline = None;
            hb.pending_ping = false;
            hb.need_flush = false;
        }
        if Pin::new(&mut self.inner).poll_ready(cx).is_ready() {
            let _ = Pin::new(&mut self.inner).start_send(protocol::Message::Close(Some(
                CloseFrame {
                    code: CloseCode::Away,
                    reason: Utf8Bytes::from_static("idle timeout"),
                },
            )));
        }
        let _ = Pin::new(&mut self.inner).poll_close(cx);
        Some(idle_timeout_error())
    }
}

impl Stream for WebSocket {
    type Item = Result<Message, Error>;

    #[inline]
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        let this = &mut *self;

        if let Some(item) = this.buffered_inbound.pop_front() {
            this.buffered_inbound.clear_recv_waker();
            return Poll::Ready(Some(item));
        }

        if this.buffered_inbound.closed
            || this
                .heartbeat
                .as_ref()
                .is_some_and(|hb| hb.closed_after_timeout)
            || this
                .idle_timeout
                .as_ref()
                .is_some_and(|idle| idle.timed_out)
        {
            this.buffered_inbound.clear_recv_waker();
            return Poll::Ready(None);
        }

        match Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(item))) => {
                this.buffered_inbound.clear_recv_waker();
                let saw_non_pong_frame = this.inner.get_mut().take_non_pong_frame_activity();
                let is_heartbeat_pong = this.heartbeat.is_some() && item.is_pong();
                if let Some(hb) = &mut this.heartbeat {
                    hb.on_inbound_activity();
                    if item.is_ping() {
                        hb.need_flush = true;
                    }
                }
                if is_heartbeat_pong && !saw_non_pong_frame {
                    if let Some(err) = this.check_and_trigger_idle_timeout(cx) {
                        return Poll::Ready(Some(Err(err)));
                    }
                } else if let Some(idle) = &mut this.idle_timeout {
                    idle.reset();
                }
                Poll::Ready(Some(Ok(Message { inner: item })))
            }
            Poll::Ready(Some(Err(e))) => {
                let _ = this.inner.get_mut().take_non_pong_frame_activity();
                this.buffered_inbound.clear_recv_waker();
                tracing::debug!("websocket poll error: {}", e);
                Poll::Ready(Some(Err(Error::other(e))))
            }
            Poll::Ready(None) => {
                let _ = this.inner.get_mut().take_non_pong_frame_activity();
                this.buffered_inbound.clear_recv_waker();
                tracing::debug!("websocket closed");
                Poll::Ready(None)
            }
            Poll::Pending => {
                if this.inner.get_mut().take_non_pong_frame_activity() {
                    if let Some(hb) = &mut this.heartbeat {
                        hb.on_inbound_activity();
                    }
                    if let Some(idle) = &mut this.idle_timeout {
                        idle.reset();
                    }
                }
                if let Some(err) = this.check_and_trigger_idle_timeout(cx) {
                    return Poll::Ready(Some(Err(err)));
                }
                let peer_send_waker = this.buffered_inbound.send_waker.clone();
                if let Err(err) = this.drive_heartbeat(cx, peer_send_waker) {
                    this.buffered_inbound.clear_recv_waker();
                    return Poll::Ready(Some(Err(err)));
                }
                this.buffered_inbound.register_recv_waker(cx.waker());
                Poll::Pending
            }
        }
    }
}

impl Sink<Message> for WebSocket {
    type Error = Error;

    #[inline]
    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = &mut *self;
        if this
            .idle_timeout
            .as_ref()
            .is_some_and(|idle| idle.timed_out)
        {
            this.buffered_inbound.clear_send_waker();
            return Poll::Ready(Err(idle_timeout_error()));
        }
        this.poll_inbound_for_sink(cx);
        if this.buffered_inbound.overflowed {
            this.buffered_inbound.clear_send_waker();
            return Poll::Ready(Err(inbound_buffer_full_error()));
        }
        let peer_recv_waker = this.buffered_inbound.recv_waker.clone();
        if let Err(err) = this.drive_heartbeat(cx, peer_recv_waker) {
            this.buffered_inbound.clear_send_waker();
            return Poll::Ready(Err(err));
        }
        let poll = Pin::new(&mut this.inner)
            .poll_ready(cx)
            .map_err(Error::other);
        if poll.is_pending() {
            this.buffered_inbound.register_send_waker(cx.waker());
        } else {
            this.buffered_inbound.clear_send_waker();
        }
        poll
    }

    #[inline]
    fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        if self.buffered_inbound.overflowed {
            return Err(inbound_buffer_full_error());
        }
        if self
            .idle_timeout
            .as_ref()
            .is_some_and(|idle| idle.timed_out)
        {
            return Err(idle_timeout_error());
        }
        if self
            .heartbeat
            .as_ref()
            .is_some_and(|hb| hb.closed_after_timeout)
        {
            return Err(heartbeat_timeout_error());
        }
        Pin::new(&mut self.inner)
            .start_send(item.inner)
            .map_err(Error::other)
    }

    #[inline]
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Result<(), Self::Error>> {
        let this = &mut *self;
        if this
            .idle_timeout
            .as_ref()
            .is_some_and(|idle| idle.timed_out)
        {
            this.buffered_inbound.clear_send_waker();
            return Poll::Ready(Err(idle_timeout_error()));
        }
        this.poll_inbound_for_sink(cx);
        if this.buffered_inbound.overflowed {
            this.buffered_inbound.clear_send_waker();
            return Poll::Ready(Err(inbound_buffer_full_error()));
        }
        let peer_recv_waker = this.buffered_inbound.recv_waker.clone();
        if let Err(err) = this.drive_heartbeat(cx, peer_recv_waker) {
            this.buffered_inbound.clear_send_waker();
            return Poll::Ready(Err(err));
        }
        let poll = Pin::new(&mut this.inner)
            .poll_flush(cx)
            .map_err(Error::other);
        if poll.is_pending() {
            this.buffered_inbound.register_send_waker(cx.waker());
        } else {
            this.buffered_inbound.clear_send_waker();
        }
        poll
    }

    #[inline]
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Result<(), Self::Error>> {
        let this = &mut *self;
        let res = Pin::new(&mut this.inner)
            .poll_close(cx)
            .map_err(Error::other);
        if res.is_ready() {
            this.buffered_inbound.clear_send_waker();
            this.buffered_inbound.wake_recv();
        }
        res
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
        assert_eq!(cfg.max_message_size, Some(super::DEFAULT_MAX_MESSAGE_SIZE));
        assert_eq!(cfg.max_frame_size, Some(super::DEFAULT_MAX_FRAME_SIZE));

        let upgraded = WebSocketUpgrade::new().write_buffer_size(8 * 1024 * 1024);
        let custom_cfg = upgraded.config.unwrap();
        assert_eq!(custom_cfg.write_buffer_size, 8 * 1024 * 1024);
        assert!(custom_cfg.max_write_buffer_size > custom_cfg.write_buffer_size);
        assert_eq!(
            custom_cfg.max_message_size,
            Some(super::DEFAULT_MAX_MESSAGE_SIZE)
        );
        assert_eq!(
            custom_cfg.max_frame_size,
            Some(super::DEFAULT_MAX_FRAME_SIZE)
        );

        let browser = WebSocketUpgrade::browser_safe();
        assert!(matches!(browser.origin_check, Some(super::OriginCheck::SameOrigin)));
        assert_eq!(browser.idle_timeout, Some(super::BROWSER_SAFE_IDLE_TIMEOUT));
        let browser_cfg = browser.config.unwrap();
        assert_eq!(
            browser_cfg.max_message_size,
            Some(super::BROWSER_SAFE_MAX_MESSAGE_SIZE)
        );
        assert_eq!(
            browser_cfg.max_frame_size,
            Some(super::BROWSER_SAFE_MAX_FRAME_SIZE)
        );
        assert_eq!(
            browser_cfg.max_write_buffer_size,
            super::DEFAULT_MAX_WRITE_BUFFER_SIZE
        );
    }

    #[test]
    fn test_websocket_upgrade_heartbeat_builders_and_debug_do_not_panic() {
        let ws = WebSocketUpgrade::new()
            .ping_interval(Duration::ZERO)
            .pong_timeout(Duration::ZERO)
            .check_origin(|_| true);
        assert_eq!(ws.ping_interval, Some(super::MIN_HEARTBEAT_DURATION));
        assert_eq!(ws.pong_timeout, Some(super::MIN_HEARTBEAT_DURATION));
        let dbg_str = format!("{ws:?}");
        assert!(dbg_str.contains("WebSocketUpgrade"));
        assert!(dbg_str.contains("Predicate(..)"));
    }

    #[tokio::test]
    async fn test_websocket_heartbeat_sends_pings_and_keeps_responsive_peer_alive() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server_pongs = Arc::new(AtomicUsize::new(0));
        let server_pongs_clone = Arc::clone(&server_pongs);

        #[derive(Clone)]
        struct HeartbeatHandler(Arc<AtomicUsize>);

        #[async_trait]
        impl Handler for HeartbeatHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let counter = Arc::clone(&self.0);
                WebSocketUpgrade::new()
                    .ping_interval(Duration::from_millis(30))
                    .pong_timeout(Duration::from_millis(200))
                    .upgrade(req, res, move |mut ws| async move {
                        while let Some(Ok(msg)) = ws.recv().await {
                            if msg.is_pong() {
                                counter.fetch_add(1, Ordering::Relaxed);
                            } else if msg.is_text() {
                                let _ = ws.send(msg).await;
                            } else if msg.is_close() {
                                break;
                            }
                        }
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(HeartbeatHandler(server_pongs_clone)))
                .await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = hyper::Request::builder()
            .uri(format!("http://{addr}/"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let res = sender.send_request(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        let upgraded = hyper::upgrade::on(res).await.unwrap();
        let mut client =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), protocol::Role::Client, None)
                .await;

        let mut client_pings = 0usize;
        let wait_pings = tokio::time::timeout(Duration::from_secs(3), async {
            while client_pings < 2 {
                if let Some(Ok(frame)) = client.next().await
                    && frame.is_ping()
                {
                    client_pings += 1;
                    // Flush tungstenite's auto-queued Pong response immediately.
                    client.flush().await.unwrap();
                }
            }
        })
        .await;
        assert!(wait_pings.is_ok(), "client should observe periodic server Ping frames");

        client
            .send(protocol::Message::text("still-alive"))
            .await
            .unwrap();
        let echoed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match client.next().await {
                    Some(Ok(frame)) if frame.is_text() => break frame.into_text().unwrap(),
                    Some(Ok(_)) => {}
                    other => panic!("unexpected client frame: {other:?}"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(echoed.as_str(), "still-alive");
        assert!(server_pongs.load(Ordering::Relaxed) >= 1);

        let _ = client.close(None).await;
        server_task.abort();
    }

    #[tokio::test]
    async fn test_websocket_heartbeat_pong_timeout_reclaims_silent_peer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Option<io::ErrorKind>>();
        let result_tx = std::sync::Mutex::new(Some(result_tx));

        struct TimeoutHandler(std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Option<io::ErrorKind>>>>);

        #[async_trait]
        impl Handler for TimeoutHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let tx = self.0.lock().unwrap().take().unwrap();
                WebSocketUpgrade::new()
                    .ping_interval(Duration::from_millis(30))
                    .pong_timeout(Duration::from_millis(40))
                    .upgrade(req, res, move |mut ws| async move {
                        let first = ws.recv().await;
                        let kind = match first {
                            Some(Err(Error::Io(ref io_err))) => Some(io_err.kind()),
                            _ => None,
                        };
                        // Subsequent recv() after timeout must terminate cleanly with None.
                        assert!(ws.recv().await.is_none());
                        let _ = tx.send(kind);
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(TimeoutHandler(result_tx)))
                .await;
        });

        // Raw TCP client completes HTTP 101 upgrade, then goes completely silent (never answers Ping).
        let mut raw = tokio::net::TcpStream::connect(addr).await.unwrap();
        let handshake = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: 6D69KGBOr4Re+Nj6zx9aQA==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        raw.write_all(handshake.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(raw.read_u8().await.unwrap());
        }

        let kind = tokio::time::timeout(Duration::from_secs(3), result_rx)
            .await
            .expect("server heartbeat should time out silent peer")
            .unwrap();
        assert_eq!(kind, Some(io::ErrorKind::TimedOut));

        drop(raw);
        server_task.abort();
    }

    #[tokio::test]
    async fn test_websocket_sink_only_drives_heartbeat_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Option<io::ErrorKind>>();
        let result_tx = std::sync::Mutex::new(Some(result_tx));

        struct PushOnlyHandler(
            std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Option<io::ErrorKind>>>>,
        );

        #[async_trait]
        impl Handler for PushOnlyHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let tx = self.0.lock().unwrap().take().unwrap();
                WebSocketUpgrade::new()
                    .pong_timeout(Duration::from_millis(60))
                    .upgrade(req, res, move |mut ws| async move {
                        let mut err_kind = None;
                        for _ in 0..20 {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            if let Err(err) = ws.send(Message::text("tick")).await {
                                if let Error::Io(io_err) = err {
                                    err_kind = Some(io_err.kind());
                                }
                                break;
                            }
                        }
                        let _ = tx.send(err_kind);
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(PushOnlyHandler(result_tx)))
                .await;
        });

        let mut raw = tokio::net::TcpStream::connect(addr).await.unwrap();
        let handshake = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: 6D69KGBOr4Re+Nj6zx9aQA==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        raw.write_all(handshake.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(raw.read_u8().await.unwrap());
        }

        let kind = tokio::time::timeout(Duration::from_secs(3), result_rx)
            .await
            .expect("push-only Sink loop should detect dead peer via pong_timeout")
            .unwrap();
        assert_eq!(kind, Some(io::ErrorKind::TimedOut));

        drop(raw);
        server_task.abort();
    }

    #[tokio::test]
    async fn test_websocket_sink_only_keeps_responsive_peer_alive_after_buffering_inbound_data() {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let ready_rx = std::sync::Mutex::new(Some(ready_rx));
        let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Vec<Message>>();
        let result_tx = std::sync::Mutex::new(Some(result_tx));

        struct SendThenRecvHandler {
            ready_rx: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
            result_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Vec<Message>>>>,
        }

        #[async_trait]
        impl Handler for SendThenRecvHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let ready = self.ready_rx.lock().unwrap().take().unwrap();
                let tx = self.result_tx.lock().unwrap().take().unwrap();
                WebSocketUpgrade::new()
                    .ping_interval(Duration::from_millis(30))
                    .pong_timeout(Duration::from_millis(70))
                    .upgrade(req, res, move |mut ws| async move {
                        ready.await.unwrap();

                        // Pure send-only phase spanning ~280ms (4x pong_timeout) without calling
                        // `ws.recv()` while 3 unread client data frames are already buffered.
                        for i in 0..14 {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            ws.send(Message::text(format!("tick-{i}")))
                                .await
                                .expect("responsive peer answering Pings must not time out");
                        }

                        // All 3 buffered application messages must still be delivered in FIFO
                        // order when `recv()` is later called.
                        let mut received = Vec::with_capacity(3);
                        for _ in 0..3 {
                            let msg = ws
                                .recv()
                                .await
                                .expect("expected buffered message")
                                .expect("expected Ok message");
                            received.push(msg);
                        }

                        ws.send(Message::text("done")).await.unwrap();
                        let _ = tx.send(received);
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(SendThenRecvHandler {
                    ready_rx,
                    result_tx,
                }))
                .await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = hyper::Request::builder()
            .uri(format!("http://{addr}/"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let res = sender.send_request(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        let upgraded = hyper::upgrade::on(res).await.unwrap();
        let mut client =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), protocol::Role::Client, None)
                .await;

        // Immediately send 3 unread application messages before the server starts its send-only
        // loop.
        client
            .send(protocol::Message::text("hello"))
            .await
            .unwrap();
        client
            .send(protocol::Message::text("subscribe"))
            .await
            .unwrap();
        client
            .send(protocol::Message::binary(vec![1_u8, 2, 3]))
            .await
            .unwrap();
        client.flush().await.unwrap();
        ready_tx.send(()).unwrap();

        let mut pings_answered = 0usize;
        let mut ticks_seen = 0usize;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(frame)) = client.next().await {
                if frame.is_ping() {
                    pings_answered += 1;
                    // Flush tungstenite's auto-queued Pong response immediately.
                    client.flush().await.unwrap();
                } else if frame.is_text() {
                    let text = frame.into_text().unwrap();
                    if text.as_str() == "done" {
                        break;
                    }
                    if text.as_str().starts_with("tick-") {
                        ticks_seen += 1;
                    }
                }
            }
        })
        .await
        .expect("client should receive all ticks and 'done'");

        assert_eq!(ticks_seen, 14);
        assert!(
            pings_answered >= 3,
            "expected multiple heartbeat pings across 4x pong_timeout, got {pings_answered}"
        );

        let received = tokio::time::timeout(Duration::from_secs(2), result_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.len(), 3);
        assert_eq!(received[0].as_str().unwrap(), "hello");
        assert_eq!(received[1].as_str().unwrap(), "subscribe");
        assert!(received[2].is_binary());
        assert_eq!(received[2].as_bytes(), &[1, 2, 3]);

        let _ = client.close(None).await;
        server_task.abort();
    }

    #[tokio::test]
    async fn test_websocket_sink_only_enforces_inbound_buffer_bounds() {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let ready_rx = std::sync::Mutex::new(Some(ready_rx));
        let (result_tx, result_rx) =
            tokio::sync::oneshot::channel::<(String, usize, String, bool)>();
        let result_tx = std::sync::Mutex::new(Some(result_tx));

        struct OverflowHandler {
            ready_rx: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
            result_tx: std::sync::Mutex<
                Option<tokio::sync::oneshot::Sender<(String, usize, String, bool)>>,
            >,
        }

        #[async_trait]
        impl Handler for OverflowHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let ready = self.ready_rx.lock().unwrap().take().unwrap();
                let tx = self.result_tx.lock().unwrap().take().unwrap();
                WebSocketUpgrade::new()
                    .ping_interval(Duration::from_millis(50))
                    .pong_timeout(Duration::from_secs(5))
                    .upgrade(req, res, move |mut ws| async move {
                        ready.await.unwrap();
                        let mut send_err = String::new();
                        for _ in 0..600 {
                            match ws.send(Message::text("tick")).await {
                                Ok(()) => tokio::time::sleep(Duration::from_millis(5)).await,
                                Err(err) => {
                                    send_err = err.to_string();
                                    break;
                                }
                            }
                        }

                        let first_len = ws.recv().await.unwrap().unwrap().as_bytes().len();
                        let second_err = ws.recv().await.unwrap().unwrap_err().to_string();
                        let ended = ws.recv().await.is_none();
                        let _ = tx.send((send_err, first_len, second_err, ended));
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(OverflowHandler {
                    ready_rx,
                    result_tx,
                }))
                .await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = hyper::Request::builder()
            .uri(format!("http://{addr}/"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let res = sender.send_request(req).await.unwrap();
        let upgraded = hyper::upgrade::on(res).await.unwrap();
        let mut client =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), protocol::Role::Client, None)
                .await;

        // Release the server's sink-only loop before streaming 1.2 MiB so platforms
        // with smaller loopback TCP windows (such as macOS, where default send+recv
        // buffers are < 1.2 MiB) do not deadlock waiting for the peer to read from
        // the kernel socket while `ws.send("tick")` drains frames into user-space
        // `buffered_inbound` (`MAX_BUFFERED_INBOUND_BYTES` = 1 MiB).
        ready_tx.send(()).unwrap();

        // Two 600 KiB frames exceed MAX_BUFFERED_INBOUND_BYTES (1 MiB).
        let payload = vec![0xAB_u8; 600 * 1024];
        tokio::time::timeout(Duration::from_secs(5), async {
            client
                .send(protocol::Message::binary(payload.clone()))
                .await
                .unwrap();
            // The second send or flush may either succeed or observe the server's
            // policy close once `MAX_BUFFERED_INBOUND_BYTES` overflows.
            let _ = client.send(protocol::Message::binary(payload)).await;
            let _ = client.flush().await;
        })
        .await
        .expect("client 1.2 MiB send must not block on TCP window");

        let (send_err, first_len, second_err, ended) =
            tokio::time::timeout(Duration::from_secs(5), result_rx)
                .await
                .unwrap()
                .unwrap();
        assert!(
            send_err.contains("inbound buffer full"),
            "unexpected send_err: {send_err}"
        );
        assert_eq!(first_len, 600 * 1024);
        assert!(
            second_err.contains("inbound buffer full"),
            "unexpected second_err: {second_err}"
        );
        assert!(ended);

        drop(client);
        server_task.abort();
    }

    #[tokio::test]
    async fn test_websocket_split_wakes_parked_recv_task_on_sink_buffering_and_idle_sink() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlagWaker(AtomicBool);
        impl Wake for FlagWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let (parked_tx, parked_rx) = tokio::sync::oneshot::channel::<()>();
        let parked_tx = std::sync::Mutex::new(Some(parked_tx));
        let (phase2_tx, phase2_rx) = tokio::sync::oneshot::channel::<()>();
        let phase2_rx = std::sync::Mutex::new(Some(phase2_rx));
        let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Vec<String>>();
        let result_tx = std::sync::Mutex::new(Some(result_tx));

        struct SplitHeartbeatHandler {
            parked_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            phase2_rx: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
            result_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Vec<String>>>>,
        }

        #[async_trait]
        impl Handler for SplitHeartbeatHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let parked_tx = self.parked_tx.lock().unwrap().take().unwrap();
                let phase2_rx = self.phase2_rx.lock().unwrap().take().unwrap();
                let result_tx = self.result_tx.lock().unwrap().take().unwrap();

                WebSocketUpgrade::new()
                    .ping_interval(Duration::from_millis(40))
                    .pong_timeout(Duration::from_millis(160))
                    .upgrade(req, res, move |ws| async move {
                        let (mut write_half, mut read_half) = ws.split();

                        // Phase 1: deterministically verify with explicit distinct wakers that
                        // `SplitSink::poll_ready` buffering an inbound message wakes the parked
                        // `SplitStream` waker even after clearing prior I/O wakeups.
                        let recv_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
                        let recv_waker = Waker::from(Arc::clone(&recv_flag));
                        {
                            let mut cx_recv = Context::from_waker(&recv_waker);
                            assert!(Pin::new(&mut read_half).poll_next(&mut cx_recv).is_pending());
                        }

                        parked_tx.send(()).unwrap();
                        phase2_rx.await.unwrap();

                        // Clear any socket-level wakeup so only `poll_inbound_for_sink` can set it.
                        recv_flag.0.store(false, Ordering::SeqCst);

                        {
                            let send_flag = Arc::new(FlagWaker(AtomicBool::new(false)));
                            let send_waker = Waker::from(send_flag);
                            let mut cx_send = Context::from_waker(&send_waker);
                            // `SplitSink::poll_ready` buffers 1 item in its local slot without
                            // locking `BiLock`; `poll_flush` locks `BiLock` and polls `WebSocket`.
                            let _ = Pin::new(&mut write_half).poll_flush(&mut cx_send);
                        }

                        assert!(
                            recv_flag.0.load(Ordering::SeqCst),
                            "buffering inbound data during SplitSink poll must wake SplitStream's waker"
                        );

                        let mut seen = Vec::new();
                        let first = read_half.next().await.unwrap().unwrap();
                        seen.push(first.as_str().unwrap().to_owned());

                        // Phase 2: spawn independent send & recv tasks; send one outbound message
                        // while no inbound data is ready (ensuring SplitSink's poll does not steal
                        // the transport read waker from SplitStream), then keep SplitSink completely
                        // idle while the client later sends a second message.
                        let (idle_sent_tx, idle_sent_rx) = tokio::sync::oneshot::channel::<()>();
                        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

                        let recv_handle = tokio::spawn(async move {
                            let mut idle_sent_tx = Some(idle_sent_tx);
                            let second = future::poll_fn(|cx| {
                                let poll = Pin::new(&mut read_half).poll_next(cx);
                                if poll.is_pending()
                                    && let Some(tx) = idle_sent_tx.take()
                                {
                                    let _ = tx.send(());
                                }
                                poll
                            })
                            .await
                            .unwrap()
                            .unwrap();
                            seen.push(second.as_str().unwrap().to_owned());
                            let _ = done_tx.send(());
                            seen
                        });

                        idle_sent_rx.await.unwrap();
                        // Send one message while `recv_handle` is already parked, then stop polling
                        // `write_half` until `recv_handle` receives the peer's subsequent message.
                        write_half
                            .send(Message::text("server-ready-for-second"))
                            .await
                            .unwrap();
                        done_rx.await.unwrap();
                        let _ = write_half.close().await;

                        let seen = recv_handle.await.unwrap();
                        let _ = result_tx.send(seen);
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(SplitHeartbeatHandler {
                    parked_tx,
                    phase2_rx,
                    result_tx,
                }))
                .await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = hyper::Request::builder()
            .uri(format!("http://{addr}/"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let res = sender.send_request(req).await.unwrap();
        let upgraded = hyper::upgrade::on(res).await.unwrap();
        let mut client =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), protocol::Role::Client, None)
                .await;

        parked_rx.await.unwrap();
        client
            .send(protocol::Message::text("first-via-sink-buffer"))
            .await
            .unwrap();
        client.flush().await.unwrap();
        // Give loopback TCP a moment so `SplitSink::poll_ready` immediately reads the frame.
        tokio::time::sleep(Duration::from_millis(15)).await;
        phase2_tx.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(Ok(frame)) = client.next().await {
                if frame.is_ping() {
                    client.flush().await.unwrap();
                } else if frame.is_text() && frame.into_text().unwrap().as_str() == "server-ready-for-second" {
                    break;
                }
            }
        })
        .await
        .expect("client should receive server-ready-for-second");

        client
            .send(protocol::Message::text("second-while-sink-idle"))
            .await
            .unwrap();
        client.flush().await.unwrap();

        let seen = tokio::time::timeout(Duration::from_secs(3), result_rx)
            .await
            .expect("split receiver task must not stall awaiting inbound frames")
            .unwrap();
        assert_eq!(
            seen,
            vec![
                "first-via-sink-buffer".to_owned(),
                "second-while-sink-idle".to_owned()
            ]
        );

        drop(client);
        server_task.abort();
    }

    #[tokio::test]
    async fn test_websocket_split_idle_sink_preserves_recv_heartbeat_timer_wakeups() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Exercise both timer handoff cases with a completely silent raw TCP peer:
        //  - `delay_before_send = false`: `SplitSink::send` polls `ping_timer` (Pending) before
        //    going permanently idle on an unrelated channel.
        //  - `delay_before_send = true`: `SplitSink::send` fires `ping_timer`, emits the `Ping`
        //    probe, and arms `pong_deadline` before going permanently idle on an unrelated channel.
        for delay_before_send in [false, true] {
            let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Option<io::ErrorKind>>();
            let result_tx = std::sync::Mutex::new(Some(result_tx));

            struct SplitIdleSenderHandler {
                delay_before_send: bool,
                result_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Option<io::ErrorKind>>>>,
            }

            #[async_trait]
            impl Handler for SplitIdleSenderHandler {
                async fn handle(
                    &self,
                    req: &mut Request,
                    _depot: &mut Depot,
                    res: &mut Response,
                    _ctrl: &mut FlowCtrl,
                ) {
                    let delay_before_send = self.delay_before_send;
                    let result_tx = self.result_tx.lock().unwrap().take().unwrap();

                    WebSocketUpgrade::new()
                        .ping_interval(Duration::from_millis(30))
                        .pong_timeout(Duration::from_millis(60))
                        .upgrade(req, res, move |ws| async move {
                            let (mut write_half, mut read_half) = ws.split();
                            let (parked_tx, parked_rx) = tokio::sync::oneshot::channel::<()>();
                            let (_never_tx, never_rx) = tokio::sync::oneshot::channel::<()>();

                            let recv_task = tokio::spawn(async move {
                                let mut parked_tx = Some(parked_tx);
                                let first = future::poll_fn(|cx| {
                                    let poll = Pin::new(&mut read_half).poll_next(cx);
                                    if poll.is_pending()
                                        && let Some(tx) = parked_tx.take()
                                    {
                                        let _ = tx.send(());
                                    }
                                    poll
                                })
                                .await;
                                match first {
                                    Some(Err(Error::Io(io_err))) => Some(io_err.kind()),
                                    _ => None,
                                }
                            });

                            let send_task = tokio::spawn(async move {
                                parked_rx.await.unwrap();
                                if delay_before_send {
                                    // Let `ping_timer` elapse so `SplitSink::send` itself emits
                                    // `Ping` and registers `pong_deadline` before going idle.
                                    tokio::time::sleep(Duration::from_millis(40)).await;
                                }
                                write_half.send(Message::text("one-shot")).await.unwrap();
                                // Park forever on an unrelated channel without polling `write_half`.
                                let _ = never_rx.await;
                            });

                            let kind = recv_task.await.unwrap();
                            send_task.abort();
                            let _ = result_tx.send(kind);
                        })
                        .await
                        .unwrap();
                }
            }

            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let server_task = tokio::spawn(async move {
                Server::new(acceptor)
                    .serve(Router::new().goal(SplitIdleSenderHandler {
                        delay_before_send,
                        result_tx,
                    }))
                    .await;
            });

            // Raw TCP client completes the HTTP upgrade handshake and then stays completely
            // silent (never sending frames, replying to Pings, or closing the socket).
            let mut raw = tokio::net::TcpStream::connect(addr).await.unwrap();
            let handshake = format!(
                "GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: 6D69KGBOr4Re+Nj6zx9aQA==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            raw.write_all(handshake.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(raw.read_u8().await.unwrap());
            }

            let kind = tokio::time::timeout(Duration::from_secs(3), result_rx)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "parked SplitStream must still wake on heartbeat timers after SplitSink goes idle (delay_before_send={delay_before_send})"
                    )
                })
                .unwrap();
            assert_eq!(
                kind,
                Some(io::ErrorKind::TimedOut),
                "delay_before_send={delay_before_send}"
            );

            drop(raw);
            server_task.abort();
        }
    }

    #[test]
    fn with_config_clamps_unbounded_write_buffer_unless_explicitly_opted_out() {
        let ws_default = WebSocketUpgrade::with_config(WebSocketConfig::default());
        assert_eq!(
            ws_default.config.unwrap().max_write_buffer_size,
            DEFAULT_MAX_WRITE_BUFFER_SIZE
        );

        let mut large_min = WebSocketConfig::default();
        large_min.write_buffer_size = 8 * 1024 * 1024;
        let ws_large = WebSocketUpgrade::with_config(large_min);
        assert_eq!(
            ws_large.config.unwrap().max_write_buffer_size,
            8 * 1024 * 1024 + DEFAULT_MAX_WRITE_BUFFER_SIZE
        );

        let mut explicit = WebSocketConfig::default();
        explicit.max_write_buffer_size = 16 * 1024 * 1024;
        let ws_explicit = WebSocketUpgrade::with_config(explicit);
        assert_eq!(
            ws_explicit.config.unwrap().max_write_buffer_size,
            16 * 1024 * 1024
        );

        let ws_unbounded = WebSocketUpgrade::new().with_unbounded_write_buffer();
        assert_eq!(ws_unbounded.config.unwrap().max_write_buffer_size, usize::MAX);
    }

    #[tokio::test]
    async fn require_same_origin_enforces_host_port_and_https_scheme_across_direct_and_proxy_cases() {
        use salvo_core::http::uri::Scheme;
        fn build_ws_req(
            url: &str,
            host_header: Option<&str>,
            origin_header: Option<&str>,
        ) -> Request {
            let mut builder = salvo_core::test::TestClient::get(url)
                .add_header("connection", "upgrade", true)
                .add_header("upgrade", "websocket", true)
                .add_header("sec-websocket-version", "13", true)
                .add_header("sec-websocket-key", "6D69KGBOr4Re+Nj6zx9aQA==", true);
            if let Some(host) = host_header {
                builder = builder.add_header("host", host, true);
            }
            if let Some(origin) = origin_header {
                builder = builder.add_header("origin", origin, true);
            }
            let mut req = builder.build();
            *req.version_mut() = salvo_core::http::Version::HTTP_11;
            req
        }

        let upgrader = WebSocketUpgrade::new().require_same_origin();
        assert!(format!("{upgrader:?}").contains("SameOrigin"));

        // 1. Direct HTTP: matching default/explicit ports and IPv6 pass origin check (and then
        //    hit missing `OnUpgrade` -> 400 rather than 403 Forbidden).
        for (url, host, origin) in [
            ("http://app.example/ws", Some("app.example"), "http://app.example"),
            ("http://app.example/ws", Some("app.example"), "http://APP.EXAMPLE:80"),
            (
                "http://app.example:8080/ws",
                Some("app.example:8080"),
                "http://app.example:8080",
            ),
            ("http://[::1]:8080/ws", Some("[::1]:8080"), "http://[::1]:8080"),
        ] {
            let mut req = build_ws_req(url, host, Some(origin));
            let mut res = Response::new();
            let err = upgrader
                .upgrade(&mut req, &mut res, |_ws| async {})
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                StatusCode::BAD_REQUEST,
                "expected same-origin check to pass for url={url} host={host:?} origin={origin}"
            );
        }

        // Plaintext HTTP requests reject `https://` `Origin` headers unless trusted proxy
        // middleware marks `req.scheme()` as `https`.
        for (url, host, origin) in [
            ("http://app.example/ws", Some("app.example"), "https://app.example"),
            ("http://app.example/ws", Some("app.example"), "https://app.example:443"),
            ("http://app.example:443/ws", Some("app.example:443"), "https://app.example"),
        ] {
            let mut req = build_ws_req(url, host, Some(origin));
            let err = upgrader
                .upgrade(&mut req, &mut Response::new(), |_ws| async {})
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                StatusCode::FORBIDDEN,
                "expected plaintext HTTP request to reject https origin: url={url} origin={origin}"
            );
        }

        // When `TrustedProxies` (or trusted middleware) updates `req.scheme()` to `https`,
        // `Origin: https://app.example` passes while `Origin: http://app.example` is rejected (403).
        let mut proxied_https = build_ws_req(
            "http://app.example/ws",
            Some("app.example"),
            Some("https://app.example"),
        );
        *proxied_https.scheme_mut() = Scheme::HTTPS;
        assert_eq!(
            upgrader
                .upgrade(&mut proxied_https, &mut Response::new(), |_ws| async {})
                .await
                .unwrap_err()
                .code,
            StatusCode::BAD_REQUEST
        );

        let mut proxied_https_downgrade = build_ws_req(
            "http://app.example/ws",
            Some("app.example"),
            Some("http://app.example"),
        );
        *proxied_https_downgrade.scheme_mut() = Scheme::HTTPS;
        assert_eq!(
            upgrader
                .upgrade(
                    &mut proxied_https_downgrade,
                    &mut Response::new(),
                    |_ws| async {},
                )
                .await
                .unwrap_err()
                .code,
            StatusCode::FORBIDDEN
        );

        // 2. Direct HTTPS: `https://` passes, while downgraded `http://` is rejected with 403!
        let mut https_ok = build_ws_req(
            "https://app.example/ws",
            Some("app.example"),
            Some("https://app.example"),
        );
        assert_eq!(
            upgrader
                .upgrade(&mut https_ok, &mut Response::new(), |_ws| async {})
                .await
                .unwrap_err()
                .code,
            StatusCode::BAD_REQUEST
        );

        let mut https_downgrade = build_ws_req(
            "https://app.example/ws",
            Some("app.example"),
            Some("http://app.example"),
        );
        assert_eq!(
            upgrader
                .upgrade(&mut https_downgrade, &mut Response::new(), |_ws| async {})
                .await
                .unwrap_err()
                .code,
            StatusCode::FORBIDDEN
        );

        // 3. Missing, cross-origin, port-mismatched, userinfo, path-suffixed, or `null` Origins -> 403.
        for bad_origin in [
            None,
            Some("null"),
            Some("http://evil.example"),
            Some("https://evil.example"),
            Some("http://app.example:8080"),
            Some("https://app.example:8443"),
            Some("http://app.example@evil.example"),
            Some("http://app.example/extra"),
            Some("http://app.example?q=1"),
            Some("ws://app.example"),
        ] {
            let mut req = build_ws_req("http://app.example/ws", Some("app.example"), bad_origin);
            let err = upgrader
                .upgrade(&mut req, &mut Response::new(), |_ws| async {})
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                StatusCode::FORBIDDEN,
                "expected 403 Forbidden for origin={bad_origin:?}"
            );
        }
    }

    #[test]
    fn max_message_and_frame_size_builders_preserve_write_buffer_clamp() {
        // Accepts `Option<usize>` (`Some(...)` and `None`) as well as bare `usize` while
        // keeping `max_write_buffer_size` clamped to `DEFAULT_MAX_WRITE_BUFFER_SIZE`.
        let ws_some = WebSocketUpgrade::new()
            .max_message_size(Some(64 * 1024))
            .max_frame_size(Some(16 * 1024));
        let cfg_some = ws_some.config.unwrap();
        assert_eq!(cfg_some.max_message_size, Some(64 * 1024));
        assert_eq!(cfg_some.max_frame_size, Some(16 * 1024));
        assert_eq!(cfg_some.max_write_buffer_size, DEFAULT_MAX_WRITE_BUFFER_SIZE);

        let ws_none = WebSocketUpgrade::new()
            .max_message_size(None)
            .max_frame_size(None);
        let cfg_none = ws_none.config.unwrap();
        assert_eq!(cfg_none.max_message_size, None);
        assert_eq!(cfg_none.max_frame_size, None);
        assert_eq!(cfg_none.max_write_buffer_size, DEFAULT_MAX_WRITE_BUFFER_SIZE);

        let ws_usize = WebSocketUpgrade::new()
            .max_message_size(1024usize)
            .max_frame_size(512usize)
            .idle_timeout(Duration::ZERO);
        assert_eq!(ws_usize.idle_timeout, None);
        let cfg_usize = ws_usize.config.unwrap();
        assert_eq!(cfg_usize.max_message_size, Some(1024));
        assert_eq!(cfg_usize.max_frame_size, Some(512));
        assert_eq!(cfg_usize.max_write_buffer_size, DEFAULT_MAX_WRITE_BUFFER_SIZE);
    }

    #[tokio::test]
    async fn max_message_size_and_max_frame_size_reject_oversized_inbound_payloads() {
        for (limit_frame, max_msg, max_frame) in
            [(false, Some(128usize), Some(256usize)), (true, Some(512usize), Some(64usize))]
        {
            let (result_tx, result_rx) =
                tokio::sync::oneshot::channel::<(Option<String>, bool)>();
            let result_tx = std::sync::Mutex::new(Some(result_tx));

            struct SizeLimitHandler {
                max_msg: Option<usize>,
                max_frame: Option<usize>,
                result_tx:
                    std::sync::Mutex<Option<tokio::sync::oneshot::Sender<(Option<String>, bool)>>>,
            }

            #[async_trait]
            impl Handler for SizeLimitHandler {
                async fn handle(
                    &self,
                    req: &mut Request,
                    _depot: &mut Depot,
                    res: &mut Response,
                    _ctrl: &mut FlowCtrl,
                ) {
                    let tx = self.result_tx.lock().unwrap().take().unwrap();
                    WebSocketUpgrade::new()
                        .max_message_size(self.max_msg)
                        .max_frame_size(self.max_frame)
                        .upgrade(req, res, move |mut ws| async move {
                            let first = ws
                                .recv()
                                .await
                                .and_then(Result::ok)
                                .and_then(|m| m.as_str().ok().map(str::to_owned));
                            let second_is_err = matches!(ws.recv().await, Some(Err(_)));
                            let _ = tx.send((first, second_is_err));
                        })
                        .await
                        .unwrap();
                }
            }

            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let server_task = tokio::spawn(async move {
                Server::new(acceptor)
                    .serve(Router::new().goal(SizeLimitHandler {
                        max_msg,
                        max_frame,
                        result_tx,
                    }))
                    .await;
            });

            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
                .await
                .unwrap();
            tokio::spawn(async move {
                let _ = conn.with_upgrades().await;
            });
            let req = hyper::Request::builder()
                .uri(format!("http://{addr}/"))
                .header(UPGRADE, "websocket")
                .header(CONNECTION, "Upgrade")
                .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
                .header(SEC_WEBSOCKET_VERSION, "13")
                .body(http_body_util::Empty::<hyper::body::Bytes>::new())
                .unwrap();
            let res = sender.send_request(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
            let upgraded = hyper::upgrade::on(res).await.unwrap();
            let mut client = WebSocketStream::from_raw_socket(
                TokioIo::new(upgraded),
                protocol::Role::Client,
                None,
            )
            .await;

            // Within limit succeeds.
            client
                .send(protocol::Message::text("small-ok"))
                .await
                .unwrap();
            // Oversized payload triggers frame/message size violation on server.
            let oversized_len = if limit_frame { 96 } else { 192 };
            client
                .send(protocol::Message::binary(vec![b'x'; oversized_len]))
                .await
                .unwrap();
            client.flush().await.unwrap();

            let (first, second_is_err) = tokio::time::timeout(Duration::from_secs(3), result_rx)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first.as_deref(), Some("small-ok"));
            assert!(
                second_is_err,
                "expected oversized payload to be rejected (limit_frame={limit_frame})"
            );

            drop(client);
            server_task.abort();
        }
    }

    #[tokio::test]
    async fn idle_timeout_resets_on_inbound_messages_and_terminates_when_idle() {
        let (result_tx, result_rx) =
            tokio::sync::oneshot::channel::<(Vec<String>, Option<io::ErrorKind>, bool)>();
        let result_tx = std::sync::Mutex::new(Some(result_tx));

        struct IdleHandler(
            std::sync::Mutex<
                Option<tokio::sync::oneshot::Sender<(Vec<String>, Option<io::ErrorKind>, bool)>>,
            >,
        );

        #[async_trait]
        impl Handler for IdleHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let tx = self.0.lock().unwrap().take().unwrap();
                WebSocketUpgrade::new()
                    .idle_timeout(Duration::from_millis(80))
                    .upgrade(req, res, move |mut ws| async move {
                        let mut received = Vec::new();
                        let mut timeout_kind = None;
                        while let Some(item) = ws.recv().await {
                            match item {
                                Ok(msg) => {
                                    if let Ok(text) = msg.as_str() {
                                        received.push(text.to_owned());
                                        let _ = ws.send(Message::text(text.to_owned())).await;
                                    }
                                }
                                Err(Error::Io(io_err)) => {
                                    timeout_kind = Some(io_err.kind());
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        // Subsequent recv() after idle timeout must yield None cleanly.
                        let ended_with_none = ws.recv().await.is_none();
                        let _ = tx.send((received, timeout_kind, ended_with_none));
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(IdleHandler(result_tx)))
                .await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = hyper::Request::builder()
            .uri(format!("http://{addr}/"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let res = sender.send_request(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        let upgraded = hyper::upgrade::on(res).await.unwrap();
        let mut client =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), protocol::Role::Client, None)
                .await;

        // Send 4 messages spaced 35ms apart (total 140ms > 80ms idle_timeout), proving active
        // inbound frames reset the idle deadline without timing out.
        for i in 0..4 {
            tokio::time::sleep(Duration::from_millis(35)).await;
            let text = format!("msg-{i}");
            client
                .send(protocol::Message::text(text.clone()))
                .await
                .unwrap();
            let echoed = tokio::time::timeout(Duration::from_secs(2), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(echoed.into_text().unwrap().as_str(), text);
        }

        // Now go idle for > 80ms; server must terminate the idle WebSocket automatically.
        let (received, timeout_kind, ended_with_none) =
            tokio::time::timeout(Duration::from_secs(3), result_rx)
                .await
                .expect("idle websocket should terminate after idle_timeout")
                .unwrap();
        assert_eq!(received, vec!["msg-0", "msg-1", "msg-2", "msg-3"]);
        assert_eq!(timeout_kind, Some(io::ErrorKind::TimedOut));
        assert!(ended_with_none);

        drop(client);
        server_task.abort();
    }

    #[tokio::test]
    async fn continuous_pong_flood_with_heartbeat_cannot_bypass_idle_timeout() {
        let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Option<io::ErrorKind>>();
        let result_tx = std::sync::Mutex::new(Some(result_tx));

        struct PongFloodHandler(
            std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Option<io::ErrorKind>>>>,
        );

        #[async_trait]
        impl Handler for PongFloodHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let tx = self.0.lock().unwrap().take().unwrap();
                WebSocketUpgrade::new()
                    .ping_interval(Duration::from_millis(200))
                    .pong_timeout(Duration::from_millis(500))
                    .idle_timeout(Duration::from_millis(75))
                    .upgrade(req, res, move |mut ws| async move {
                        let mut timeout_kind = None;
                        while let Some(item) = ws.recv().await {
                            match item {
                                Ok(_pong) => {
                                    // Simulate slow consumer so ready Pongs stay queued in socket.
                                    tokio::time::sleep(Duration::from_millis(12)).await;
                                }
                                Err(Error::Io(io_err)) => {
                                    timeout_kind = Some(io_err.kind());
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        let _ = tx.send(timeout_kind);
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(PongFloodHandler(result_tx)))
                .await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = hyper::Request::builder()
            .uri(format!("http://{addr}/"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let res = sender.send_request(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        let upgraded = hyper::upgrade::on(res).await.unwrap();
        let mut client =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), protocol::Role::Client, None)
                .await;

        let flood_task = tokio::spawn(async move {
            for _ in 0..100 {
                if client
                    .send(protocol::Message::Pong(Bytes::new()))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
        });

        let timeout_kind = tokio::time::timeout(Duration::from_secs(2), result_rx)
            .await
            .expect("pong flood must still trigger idle_timeout")
            .unwrap();
        assert_eq!(timeout_kind, Some(io::ErrorKind::TimedOut));

        flood_task.abort();
        server_task.abort();
    }

    #[tokio::test]
    async fn non_final_fragmented_frames_reset_idle_timeout_during_message_assembly() {
        use tokio::io::AsyncWriteExt as _;

        fn encode_masked_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
            assert!(payload.len() <= 125);
            let mask = [0x37u8, 0xfa, 0x21, 0x3d];
            let mut frame = Vec::with_capacity(6 + payload.len());
            frame.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0f));
            frame.push(0x80 | (payload.len() as u8));
            frame.extend_from_slice(&mask);
            for (i, &b) in payload.iter().enumerate() {
                frame.push(b ^ mask[i % 4]);
            }
            frame
        }

        let (result_tx, result_rx) =
            tokio::sync::oneshot::channel::<(Vec<String>, Option<io::ErrorKind>)>();
        let result_tx = std::sync::Mutex::new(Some(result_tx));

        struct FragmentHandler(
            std::sync::Mutex<Option<tokio::sync::oneshot::Sender<(Vec<String>, Option<io::ErrorKind>)>>>,
        );

        #[async_trait]
        impl Handler for FragmentHandler {
            async fn handle(
                &self,
                req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                let tx = self.0.lock().unwrap().take().unwrap();
                WebSocketUpgrade::new()
                    .idle_timeout(Duration::from_millis(80))
                    .upgrade(req, res, move |mut ws| async move {
                        let mut messages = Vec::new();
                        let mut timeout_kind = None;
                        while let Some(item) = ws.recv().await {
                            match item {
                                Ok(msg) => {
                                    if let Ok(s) = msg.as_str() {
                                        messages.push(s.to_owned());
                                    }
                                }
                                Err(Error::Io(io_err)) => {
                                    timeout_kind = Some(io_err.kind());
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        let _ = tx.send((messages, timeout_kind));
                    })
                    .await
                    .unwrap();
            }
        }

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server_task = tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::new().goal(FragmentHandler(result_tx)))
                .await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = hyper::Request::builder()
            .uri(format!("http://{addr}/"))
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "Upgrade")
            .header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .unwrap();
        let res = sender.send_request(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        let upgraded = hyper::upgrade::on(res).await.unwrap();
        let mut raw = TokioIo::new(upgraded);

        // Total assembly spans ~160ms (2x the 80ms `idle_timeout`), with each fragment
        // arriving every 40ms (< 80ms). Non-final fragments must keep resetting the deadline.
        let fragments = [
            (false, 0x01u8, b"frag-1|".as_slice()),
            (false, 0x00u8, b"frag-2|".as_slice()),
            (false, 0x00u8, b"frag-3|".as_slice()),
            (true, 0x00u8, b"frag-4".as_slice()),
        ];
        for (idx, (fin, opcode, bytes)) in fragments.into_iter().enumerate() {
            if idx > 0 {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let wire = encode_masked_frame(fin, opcode, bytes);
            raw.write_all(&wire).await.unwrap();
            raw.flush().await.unwrap();
        }

        // After the final fragment, stop sending so `idle_timeout` closes the socket cleanly.
        let (messages, timeout_kind) =
            tokio::time::timeout(Duration::from_secs(2), result_rx)
                .await
                .expect("fragmented message should complete and then idle out")
                .unwrap();
        assert_eq!(messages, vec!["frag-1|frag-2|frag-3|frag-4"]);
        assert_eq!(timeout_kind, Some(io::ErrorKind::TimedOut));

        drop(raw);
        server_task.abort();
    }

    #[tokio::test]
    async fn browser_safe_preset_blocks_cross_origin_and_missing_origin_handshakes() {
        #[handler]
        async fn ws_endpoint(req: &mut Request, res: &mut Response) -> Result<(), StatusError> {
            WebSocketUpgrade::browser_safe()
                .upgrade(req, res, |_ws| async {})
                .await
        }

        let service = Service::new(Router::with_path("ws").goal(ws_endpoint));

        // Missing Origin is rejected with 403 Forbidden.
        let no_origin = TestClient::get("https://app.example.com/ws")
            .add_header(CONNECTION, "Upgrade", true)
            .add_header(UPGRADE, "websocket", true)
            .add_header(SEC_WEBSOCKET_VERSION, "13", true)
            .add_header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==", true)
            .send(&service)
            .await;
        assert_eq!(no_origin.status_code, Some(StatusCode::FORBIDDEN));

        // Cross-site Origin is rejected with 403 Forbidden.
        let cross_origin = TestClient::get("https://app.example.com/ws")
            .add_header(ORIGIN, "https://evil.example.com", true)
            .add_header(CONNECTION, "Upgrade", true)
            .add_header(UPGRADE, "websocket", true)
            .add_header(SEC_WEBSOCKET_VERSION, "13", true)
            .add_header(SEC_WEBSOCKET_KEY, "6D69KGBOr4Re+Nj6zx9aQA==", true)
            .send(&service)
            .await;
        assert_eq!(cross_origin.status_code, Some(StatusCode::FORBIDDEN));
    }
}
