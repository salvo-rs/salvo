//! `QuinnListener` and utils.
use std::fmt::{self, Debug, Formatter};
use std::future::{Ready, ready};
use std::io::Result as IoResult;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt};
use futures_util::stream::{Once, once};
pub use quinn::ServerConfig;
use salvo_http3::quinn as http3_quinn;
use tokio_util::sync::CancellationToken;

use crate::conn::{Coupler, HttpBuilder, IntoConfigStream};
use crate::service::HyperHandler;

mod builder;
pub use builder::Builder;
mod listener;
pub use listener::{QuinnAcceptor, QuinnListener};

#[inline]
pub(crate) fn h3_code_to_varint(code: salvo_http3::error::Code) -> quinn::VarInt {
    quinn::VarInt::from_u64(code.value()).unwrap_or_default()
}

/// HTTP/3 connection.
///
/// Its QUIC handshake may still be in progress; [`Builder::serve_connection`] waits for it.
#[allow(dead_code)]
pub struct QuinnConnection {
    inner: http3_quinn::Connection,
    raw: quinn::Connection,
    /// Resolves once the QUIC handshake has completed (`true`) or timed out (`false`).
    handshake: BoxFuture<'static, bool>,
}
impl QuinnConnection {
    /// `handshake_done` also resolves if the connection closes before the handshake completes.
    pub(crate) fn new(
        raw: quinn::Connection,
        handshake_done: quinn::ZeroRttAccepted,
        handshake_timeout: Option<Duration>,
    ) -> Self {
        let timeout = handshake_timeout.unwrap_or(Duration::MAX);
        let handshake = tokio::time::timeout(timeout, handshake_done).map(|done| done.is_ok());
        Self {
            inner: http3_quinn::Connection::new(raw.clone()),
            raw,
            handshake: handshake.boxed(),
        }
    }
    /// Get inner quinn connection.
    #[must_use]
    pub fn into_inner(self) -> http3_quinn::Connection {
        self.inner
    }

    /// Get the underlying Quinn connection.
    #[must_use]
    pub fn quinn(&self) -> &quinn::Connection {
        &self.raw
    }
}
impl Debug for QuinnConnection {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuinnConnection").finish()
    }
}
impl Deref for QuinnConnection {
    type Target = http3_quinn::Connection;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl DerefMut for QuinnConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// QUIC connection coupler.
pub struct QuinnCoupler;
impl Coupler for QuinnCoupler {
    type Stream = QuinnConnection;

    fn couple(
        &self,
        stream: Self::Stream,
        handler: HyperHandler,
        builder: Arc<HttpBuilder>,
        graceful_stop_token: Option<CancellationToken>,
    ) -> BoxFuture<'static, IoResult<()>> {
        async move {
            builder
                .quinn
                .serve_connection(stream, handler, graceful_stop_token)
                .await
        }
        .boxed()
    }
}
impl Debug for QuinnCoupler {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuinnCoupler").finish()
    }
}

impl IntoConfigStream<Self> for ServerConfig {
    type Stream = Once<Ready<Self>>;

    fn into_stream(self) -> Self::Stream {
        once(ready(self))
    }
}

impl IntoConfigStream<ServerConfig> for quinn::crypto::rustls::QuicServerConfig {
    type Stream = Once<Ready<ServerConfig>>;

    fn into_stream(self) -> Self::Stream {
        once(ready(ServerConfig::with_crypto(Arc::new(self))))
    }
}
