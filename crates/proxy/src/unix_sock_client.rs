use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Debug, Formatter};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::Future;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper::upgrade::OnUpgrade;
use salvo_core::http::header::{CONNECTION, HeaderMap, UPGRADE};
use salvo_core::http::{ReqBody, ResBody, StatusCode, Version};
use salvo_core::rt::tokio::TokioIo;
use salvo_core::{BoxedError, Error};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;

#[cfg(unix)]
use crate::{Client, Proxy, UpstreamProtocol, Upstreams};
use crate::{HyperRequest, HyperResponse};

const UNIX_SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MAX_IDLE_PER_SOCKET: usize = 16;
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_TRACKED_SOCKETS: usize = 64;

struct IdleConnection {
    sender: SendRequest<ReqBody>,
    idle_since: Instant,
}

#[derive(Default)]
struct PoolBuckets {
    buckets: HashMap<PathBuf, VecDeque<IdleConnection>>,
    order: VecDeque<PathBuf>,
}

pub(crate) struct UnixConnPool {
    max_idle_per_socket: usize,
    idle_timeout: Duration,
    max_sockets: usize,
    inner: Mutex<PoolBuckets>,
}

impl Debug for UnixConnPool {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnixConnPool")
            .field("max_idle_per_socket", &self.max_idle_per_socket)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_sockets", &self.max_sockets)
            .finish_non_exhaustive()
    }
}

impl Default for UnixConnPool {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_IDLE_PER_SOCKET, DEFAULT_IDLE_TIMEOUT)
    }
}

impl UnixConnPool {
    pub(crate) fn new(max_idle_per_socket: usize, idle_timeout: Duration) -> Self {
        Self {
            max_idle_per_socket,
            idle_timeout,
            max_sockets: DEFAULT_MAX_TRACKED_SOCKETS,
            inner: Mutex::new(PoolBuckets::default()),
        }
    }

    #[inline]
    fn is_enabled(&self) -> bool {
        self.max_idle_per_socket > 0 && !self.idle_timeout.is_zero()
    }

    fn checkout(&self, key: &Path) -> Option<SendRequest<ReqBody>> {
        if !self.is_enabled() {
            return None;
        }
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut chosen = None;
        let mut remove_bucket = false;
        if let Some(bucket) = guard.buckets.get_mut(key) {
            bucket.retain(|entry| {
                !entry.sender.is_closed()
                    && now.saturating_duration_since(entry.idle_since) < self.idle_timeout
            });
            // Prefer an immediately ready MRU connection (`is_ready() == true`), falling back
            // to a non-closed entry whose background hyper task needs one poll turn after EOF.
            if let Some(ready_pos) = bucket.iter().rposition(|entry| entry.sender.is_ready()) {
                chosen = bucket.remove(ready_pos).map(|entry| entry.sender);
            } else {
                chosen = bucket.pop_back().map(|entry| entry.sender);
            }
            remove_bucket = bucket.is_empty();
        }
        if remove_bucket {
            guard.buckets.remove(key);
            guard.order.retain(|tracked| tracked.as_path() != key);
        }
        chosen
    }

    fn checkin(&self, key: PathBuf, sender: SendRequest<ReqBody>) {
        if !self.is_enabled() || sender.is_closed() {
            return;
        }
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Evict stale entries and empty buckets across the pool when adding a new key.
        if !guard.buckets.contains_key(&key) && guard.buckets.len() >= self.max_sockets {
            let idle_timeout = self.idle_timeout;
            let mut empty_keys = Vec::new();
            for (k, bucket) in &mut guard.buckets {
                bucket.retain(|entry| {
                    !entry.sender.is_closed()
                        && now.saturating_duration_since(entry.idle_since) < idle_timeout
                });
                if bucket.is_empty() {
                    empty_keys.push(k.clone());
                }
            }
            for k in empty_keys {
                guard.buckets.remove(&k);
                guard.order.retain(|tracked| tracked != &k);
            }
            while guard.buckets.len() >= self.max_sockets {
                let Some(oldest_key) = guard.order.pop_front() else {
                    break;
                };
                guard.buckets.remove(&oldest_key);
            }
        }

        let is_new_key = !guard.buckets.contains_key(&key);
        let bucket = guard.buckets.entry(key.clone()).or_default();
        bucket.retain(|entry| {
            !entry.sender.is_closed()
                && now.saturating_duration_since(entry.idle_since) < self.idle_timeout
        });
        while bucket.len() >= self.max_idle_per_socket {
            bucket.pop_front();
        }
        bucket.push_back(IdleConnection {
            sender,
            idle_since: now,
        });
        if is_new_key {
            guard.order.push_back(key);
        }
    }

    #[cfg(test)]
    fn idle_count(&self, key: &Path) -> usize {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(bucket) = guard.buckets.get_mut(key) else {
            return 0;
        };
        bucket.retain(|entry| {
            !entry.sender.is_closed()
                && now.saturating_duration_since(entry.idle_since) < self.idle_timeout
        });
        bucket.len()
    }
}

/// Normalize a Unix socket path lexically into a pool key without blocking I/O.
///
/// Redundant `.` segments and duplicate separators are collapsed, while `..`
/// (`Component::ParentDir`) after any named component is preserved verbatim
/// because resolving `link/..` on Unix depends on whether `link` is a symlink.
pub(crate) fn normalize_socket_key(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    let mut normalized = PathBuf::new();
    let mut has_root = false;
    let mut has_normal = false;
    for component in base.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => {
                normalized.push(component.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::Normal(part) => {
                normalized.push(part);
                has_normal = true;
            }
            Component::ParentDir => {
                // In POSIX, `/..` at the filesystem root resolves to `/`; after any
                // named component, `..` must be preserved because the preceding
                // component may be a symbolic link to a different directory tree.
                if !(has_root && !has_normal) {
                    normalized.push("..");
                }
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        normalized
    }
}

fn has_connection_token(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case(expected))
}

fn is_request_poolable(req: &HyperRequest, has_upgrade: bool) -> bool {
    if has_upgrade
        || req.headers().contains_key(UPGRADE)
        || has_connection_token(req.headers(), "close")
    {
        return false;
    }
    if req.version() == Version::HTTP_10 && !has_connection_token(req.headers(), "keep-alive") {
        return false;
    }
    true
}

fn is_response_poolable(res: &hyper::Response<Incoming>) -> bool {
    if res.status() == StatusCode::SWITCHING_PROTOCOLS
        || has_connection_token(res.headers(), "close")
    {
        return false;
    }
    if res.version() == Version::HTTP_10 && !has_connection_token(res.headers(), "keep-alive") {
        return false;
    }
    true
}

/// Snapshot an idempotent request before sending it on an idle pooled connection so it
/// can be retried once on a fresh connection if the pooled socket closed while idle.
/// Non-idempotent requests (`POST`, `PATCH`, etc.) and unbuffered streaming bodies
/// return `None` and are never replayed once `send_request` starts.
fn snapshot_idempotent_retry(req: &HyperRequest) -> Option<HyperRequest> {
    if !req.method().is_idempotent() {
        return None;
    }
    let replay_body = match req.body() {
        ReqBody::None => ReqBody::None,
        ReqBody::Once(bytes) => ReqBody::Once(bytes.clone()),
        other if Body::size_hint(other).exact() == Some(0) => ReqBody::None,
        _ => return None,
    };
    let mut builder = hyper::Request::builder()
        .method(req.method().clone())
        .uri(req.uri().clone())
        .version(req.version());
    if let Some(headers) = builder.headers_mut() {
        headers.clone_from(req.headers());
    }
    builder.body(replay_body).ok()
}

struct PoolReturnOnEof {
    pool: Arc<UnixConnPool>,
    key: PathBuf,
    sender: SendRequest<ReqBody>,
}

struct PooledResponseBody {
    inner: Incoming,
    on_eof: Mutex<Option<PoolReturnOnEof>>,
}

impl PooledResponseBody {
    fn new(
        inner: Incoming,
        pool: Arc<UnixConnPool>,
        key: PathBuf,
        sender: SendRequest<ReqBody>,
    ) -> Self {
        Self {
            inner,
            on_eof: Mutex::new(Some(PoolReturnOnEof { pool, key, sender })),
        }
    }

    fn return_to_pool(&self) {
        let item = self
            .on_eof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(item) = item {
            item.pool.checkin(item.key, item.sender);
        }
    }

    fn discard_from_pool(&self) {
        let _ = self
            .on_eof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}

impl Body for PooledResponseBody {
    type Data = Bytes;
    type Error = BoxedError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(frame))) => {
                if frame.is_trailers() || self.inner.is_end_stream() {
                    self.return_to_pool();
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(None) => {
                self.return_to_pool();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(err))) => {
                self.discard_from_pool();
                Poll::Ready(Some(Err(Box::new(err))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

async fn dial_fresh_sender<S, F, Fut>(
    socket_path: &Path,
    connect_fn: &F,
) -> Result<SendRequest<ReqBody>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn(PathBuf) -> Fut + Send + Sync,
    Fut: Future<Output = Result<S, Error>> + Send,
{
    let stream = connect_fn(socket_path.to_path_buf()).await?;
    let io = TokioIo::new(stream);
    let (sender, conn) = handshake::<_, ReqBody>(io).await.map_err(Error::other)?;
    tokio::spawn(async move {
        if let Err(err) = conn.with_upgrades().await {
            tracing::debug!(error = ?err, "Unix socket HTTP/1 connection closed");
        }
    });
    Ok(sender)
}

async fn execute_pooled_with<S, F, Fut>(
    pool: &Arc<UnixConnPool>,
    proxied_request: HyperRequest,
    request_upgraded: Option<OnUpgrade>,
    socket_path: PathBuf,
    request_path: String,
    connect_fn: F,
) -> Result<HyperResponse, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn(PathBuf) -> Fut + Send + Sync,
    Fut: Future<Output = Result<S, Error>> + Send,
{
    if let Some(response) = crate::reject_connection_bound_auth(proxied_request.headers()) {
        return Ok(response);
    }

    let request_upgrade = crate::get_upgrade_type(proxied_request.headers());
    let conn_ctrl = proxied_request
        .extensions()
        .get::<salvo_core::conn::ConnCtrl>()
        .cloned();
    let upgrade_idle_timeout = proxied_request
        .extensions()
        .get::<crate::UpgradeIdleTimeout>()
        .map(|cfg| cfg.0);
    let allow_pool = is_request_poolable(&proxied_request, request_upgrade.is_some());
    let pool_key = normalize_socket_key(&socket_path);

    let (mut parts, body) = proxied_request.into_parts();
    parts.uri = request_path.parse().map_err(Error::other)?;
    let final_request = HyperRequest::from_parts(parts, body);

    // Attempt to reuse an idle pooled connection when eligible.
    let mut pooled_sender = None;
    if allow_pool {
        while let Some(mut candidate) = pool.checkout(&pool_key) {
            if candidate.is_closed() {
                continue;
            }
            // Poll `ready()` BEFORE handing `final_request` to hyper. If the upstream
            // closed the idle socket, `ready()` fails here while `final_request` is
            // still completely untransmitted and owned by us (even for POST/PATCH).
            match timeout(UNIX_SOCKET_CONNECT_TIMEOUT, candidate.ready()).await {
                Ok(Ok(())) if candidate.is_ready() && !candidate.is_closed() => {
                    pooled_sender = Some(candidate);
                    break;
                }
                _ => {}
            }
        }
    }

    let (sender, mut response) = if let Some(mut sender) = pooled_sender {
        let retry_snapshot = snapshot_idempotent_retry(&final_request);
        match sender.send_request(final_request).await {
            Ok(response) => (sender, response),
            Err(err) => {
                // Only retry on a fresh socket if the request is idempotent and its body
                // was safely snapshotted; never replay non-idempotent POST/PATCH writes.
                let Some(retry_request) = retry_snapshot else {
                    return Err(Error::other(err));
                };
                let mut fresh = dial_fresh_sender(&socket_path, &connect_fn).await?;
                let response = fresh
                    .send_request(retry_request)
                    .await
                    .map_err(Error::other)?;
                (fresh, response)
            }
        }
    } else {
        let mut fresh = dial_fresh_sender(&socket_path, &connect_fn).await?;
        let response = fresh
            .send_request(final_request)
            .await
            .map_err(Error::other)?;
        (fresh, response)
    };

    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let selected = crate::get_upgrade_type(response.headers());
        if !crate::upgrade_types_match(request_upgrade.as_deref(), selected.as_deref()) {
            return Err(Error::other("upgrade type mismatch"));
        }
        let request_upgraded = request_upgraded
            .ok_or_else(|| Error::other("request does not have an upgrade extension"))?;
        let response_upgraded = hyper::upgrade::on(&mut response).await?;
        crate::spawn_upgrade(conn_ctrl, async move {
            match request_upgraded.await {
                Ok(request_upgraded) => {
                    let mut incoming = TokioIo::new(request_upgraded);
                    let mut outgoing = TokioIo::new(response_upgraded);
                    if let Err(error) =
                        crate::copy_upgraded_tunnel(&mut incoming, &mut outgoing, upgrade_idle_timeout)
                            .await
                    {
                        tracing::error!(?error, "Unix socket upgrade transfer failed");
                    }
                }
                Err(error) => tracing::debug!(?error, "Unix socket request upgrade failed"),
            }
        });
        return Ok(response.map(ResBody::from));
    }

    if allow_pool && is_response_poolable(&response) && !sender.is_closed() {
        let (mut res_parts, incoming) = response.into_parts();
        if incoming.is_end_stream() {
            pool.checkin(pool_key, sender);
            return Ok(HyperResponse::from_parts(res_parts, ResBody::from(incoming)));
        }
        if res_parts.version <= Version::HTTP_11 && Body::size_hint(&incoming).exact().is_some() {
            res_parts
                .extensions
                .insert(crate::FixedLengthHttp1Response);
        }
        let wrapped = PooledResponseBody::new(incoming, Arc::clone(pool), pool_key, sender);
        return Ok(HyperResponse::from_parts(
            res_parts,
            ResBody::Boxed(Box::pin(wrapped)),
        ));
    }

    Ok(response.map(ResBody::from))
}

#[cfg(unix)]
static DEFAULT_UNIX_POOL: std::sync::LazyLock<Arc<UnixConnPool>> =
    std::sync::LazyLock::new(|| Arc::new(UnixConnPool::default()));

#[cfg(unix)]
async fn connect_unix_stream(socket_path: PathBuf) -> Result<tokio::net::UnixStream, Error> {
    timeout(
        UNIX_SOCKET_CONNECT_TIMEOUT,
        tokio::net::UnixStream::connect(socket_path),
    )
    .await
    .map_err(|_| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Connection to unix socket timed out",
        ))
    })?
    .map_err(|e| Error::other(format!("Failed to connect to unix socket: {e}")))
}

/// A proxy [`Client`] that forwards HTTP/1.1 requests and bidirectional upgrades over Unix domain
/// sockets, pooling idle keep-alive connections across non-upgrade requests.
#[cfg(unix)]
#[derive(Default, Clone, Debug)]
pub struct UnixSockClient;

#[cfg(unix)]
impl<U> Proxy<U, UnixSockClient>
where
    U: Upstreams,
    U::Error: Into<BoxedError>,
{
    /// Create a new `Proxy` that forwards requests and tunnels upgrades over a Unix socket.
    pub fn use_unix_sock_tunnel(upstreams: U) -> Self {
        Self::new(upstreams, UnixSockClient).response_timeout(Some(Duration::from_secs(30)))
    }
}

#[cfg(unix)]
impl Client for UnixSockClient {
    type Error = Error;

    #[inline]
    fn upstream_protocol(&self) -> UpstreamProtocol {
        UpstreamProtocol::Http1
    }

    async fn execute(
        &self,
        proxied_request: HyperRequest,
        request_upgraded: Option<OnUpgrade>,
    ) -> Result<HyperResponse, Self::Error> {
        let trusted = proxied_request
            .extensions()
            .get::<crate::TrustedUnixSocketPath>();
        let (unix_sock_path, request_path) =
            crate::resolve_unix_target(proxied_request.uri(), trusted)?;
        execute_pooled_with(
            &DEFAULT_UNIX_POOL,
            proxied_request,
            request_upgraded,
            unix_sock_path.into(),
            request_path,
            connect_unix_stream,
        )
        .await
    }
}

/// A Unix domain socket proxy [`Client`] owning an isolated per-client idle connection pool.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct PooledUnixSockClient {
    max_idle_per_socket: usize,
    idle_timeout: Duration,
    pool: Arc<UnixConnPool>,
}

#[cfg(unix)]
impl Default for PooledUnixSockClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
impl PooledUnixSockClient {
    /// Construct a new Unix socket client with its own isolated keep-alive connection pool.
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_idle_per_socket: DEFAULT_MAX_IDLE_PER_SOCKET,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            pool: Arc::new(UnixConnPool::default()),
        }
    }

    /// Set the maximum number of idle keep-alive connections retained per Unix socket path.
    ///
    /// Passing `0` disables connection pooling.
    #[must_use]
    pub fn max_idle_per_socket(mut self, max_idle: usize) -> Self {
        self.max_idle_per_socket = max_idle;
        self.pool = Arc::new(UnixConnPool::new(self.max_idle_per_socket, self.idle_timeout));
        self
    }

    /// Set the maximum duration an unused connection may remain idle in the pool.
    ///
    /// Passing [`Duration::ZERO`] disables connection pooling.
    #[must_use]
    pub fn idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self.pool = Arc::new(UnixConnPool::new(self.max_idle_per_socket, self.idle_timeout));
        self
    }
}

#[cfg(unix)]
impl Client for PooledUnixSockClient {
    type Error = Error;

    #[inline]
    fn upstream_protocol(&self) -> UpstreamProtocol {
        UpstreamProtocol::Http1
    }

    async fn execute(
        &self,
        proxied_request: HyperRequest,
        request_upgraded: Option<OnUpgrade>,
    ) -> Result<HyperResponse, Self::Error> {
        let trusted = proxied_request
            .extensions()
            .get::<crate::TrustedUnixSocketPath>();
        let (unix_sock_path, request_path) =
            crate::resolve_unix_target(proxied_request.uri(), trusted)?;
        execute_pooled_with(
            &self.pool,
            proxied_request,
            request_upgraded,
            unix_sock_path.into(),
            request_path,
            connect_unix_stream,
        )
        .await
    }
}

/// A Unix proxy client with an explicit socket path, independent of HTTP paths,
/// owning a bounded per-client keep-alive connection pool.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct ConfiguredUnixSockClient {
    socket_path: PathBuf,
    max_idle_per_socket: usize,
    idle_timeout: Duration,
    pool: Arc<UnixConnPool>,
}

#[cfg(unix)]
impl UnixSockClient {
    /// Construct a [`PooledUnixSockClient`] with an isolated per-client connection pool.
    #[must_use]
    pub fn pooled() -> PooledUnixSockClient {
        PooledUnixSockClient::new()
    }

    /// Select a socket explicitly, including paths with arbitrary directory names.
    /// The upstream URI's path and query are then used only as the HTTP target.
    #[must_use]
    pub fn with_socket_path(path: impl Into<PathBuf>) -> ConfiguredUnixSockClient {
        ConfiguredUnixSockClient {
            socket_path: path.into(),
            max_idle_per_socket: DEFAULT_MAX_IDLE_PER_SOCKET,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            pool: Arc::new(UnixConnPool::default()),
        }
    }
}

#[cfg(unix)]
impl ConfiguredUnixSockClient {
    /// Set the maximum number of idle keep-alive connections retained for this socket.
    ///
    /// Passing `0` disables connection pooling.
    #[must_use]
    pub fn max_idle_per_socket(mut self, max_idle: usize) -> Self {
        self.max_idle_per_socket = max_idle;
        self.pool = Arc::new(UnixConnPool::new(self.max_idle_per_socket, self.idle_timeout));
        self
    }

    /// Set the maximum duration an unused connection may remain idle in the pool.
    ///
    /// Passing [`Duration::ZERO`] disables connection pooling.
    #[must_use]
    pub fn idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self.pool = Arc::new(UnixConnPool::new(self.max_idle_per_socket, self.idle_timeout));
        self
    }
}

#[cfg(unix)]
impl Client for ConfiguredUnixSockClient {
    type Error = Error;

    #[inline]
    fn upstream_protocol(&self) -> UpstreamProtocol {
        UpstreamProtocol::Http1
    }

    async fn execute(
        &self,
        request: HyperRequest,
        upgraded: Option<OnUpgrade>,
    ) -> Result<HyperResponse, Self::Error> {
        let target = request
            .uri()
            .path_and_query()
            .map(|v| v.as_str())
            .unwrap_or("/")
            .to_owned();
        execute_pooled_with(
            &self.pool,
            request,
            upgraded,
            self.socket_path.clone(),
            target,
            connect_unix_stream,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use hyper::service::service_fn;
    use salvo_core::http::Method;
    use tokio::io::{DuplexStream, duplex};

    use super::*;

    async fn read_body_bytes(res: HyperResponse) -> Bytes {
        let mut body = res.into_body();
        let mut out = Vec::new();
        while let Some(frame) =
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            let frame = frame.unwrap();
            if let Ok(data) = frame.into_data() {
                out.extend_from_slice(&data);
            }
        }
        Bytes::from(out)
    }

    #[test]
    fn socket_suffix_is_a_complete_path_component() {
        let uri = "http://unix/run/app.sock.d/server.sock/api?q=1"
            .parse()
            .unwrap();
        assert_eq!(
            crate::extract_unix_paths_from_uri(&uri).unwrap(),
            ("/run/app.sock.d/server.sock".into(), "/api?q=1".into())
        );
    }

    #[test]
    fn normalize_socket_key_collapses_cur_dir_but_preserves_parent_dir() {
        assert_eq!(
            normalize_socket_key(Path::new("/var/run/./server.sock")),
            normalize_socket_key(Path::new("/var/run/server.sock"))
        );
        assert_eq!(
            normalize_socket_key(Path::new("/srv/./link//.././app.sock")),
            normalize_socket_key(Path::new("/srv/link/../app.sock"))
        );
        assert_ne!(
            normalize_socket_key(Path::new("/srv/link/../app.sock")),
            normalize_socket_key(Path::new("/srv/app.sock")),
            "`link/..` must not collapse into `/srv` because `link` may be a symlink"
        );
    }

    #[tokio::test]
    async fn pool_reuses_keep_alive_connection_and_isolates_parent_dir_paths() {
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_clone = Arc::clone(&connects);

        let connector = move |_path: PathBuf| {
            let count = connects_clone.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                let (client_io, server_io) = duplex(16 * 1024);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: hyper::Request<Incoming>| async move {
                        let body = format!("conn={count}:{}", req.uri());
                        Ok::<_, Infallible>(hyper::Response::new(ResBody::from(body)))
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(TokioIo::new(server_io), svc)
                        .await;
                });
                Ok::<DuplexStream, Error>(client_io)
            }
        };

        let pool = Arc::new(UnixConnPool::new(4, Duration::from_secs(30)));

        let req1 = hyper::Request::builder()
            .method(Method::GET)
            .uri("http://unix/a")
            .body(ReqBody::None)
            .unwrap();
        let res1 = execute_pooled_with(
            &pool,
            req1,
            None,
            PathBuf::from("/run/./service.sock"),
            "/a".to_owned(),
            &connector,
        )
        .await
        .unwrap();
        assert_eq!(read_body_bytes(res1).await.as_ref(), b"conn=1:/a");
        assert_eq!(
            pool.idle_count(&normalize_socket_key(Path::new("/run/service.sock"))),
            1
        );

        let req2 = hyper::Request::builder()
            .method(Method::GET)
            .uri("http://unix/b")
            .body(ReqBody::None)
            .unwrap();
        let res2 = execute_pooled_with(
            &pool,
            req2,
            None,
            PathBuf::from("/run/service.sock"),
            "/b".to_owned(),
            &connector,
        )
        .await
        .unwrap();
        assert_eq!(read_body_bytes(res2).await.as_ref(), b"conn=1:/b");
        assert_eq!(connects.load(Ordering::SeqCst), 1);

        // A `link/..` path must not reuse `/run/service.sock`'s pooled connection.
        let req3 = hyper::Request::builder()
            .method(Method::GET)
            .uri("http://unix/c")
            .body(ReqBody::None)
            .unwrap();
        let res3 = execute_pooled_with(
            &pool,
            req3,
            None,
            PathBuf::from("/run/link/../service.sock"),
            "/c".to_owned(),
            &connector,
        )
        .await
        .unwrap();
        assert_eq!(read_body_bytes(res3).await.as_ref(), b"conn=2:/c");
        assert_eq!(connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn pool_bypasses_connection_close_and_enforces_max_idle_and_ttl() {
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_clone = Arc::clone(&connects);
        let send_server_close = Arc::new(AtomicBool::new(false));
        let send_server_close_clone = Arc::clone(&send_server_close);

        let connector = move |_path: PathBuf| {
            connects_clone.fetch_add(1, Ordering::SeqCst);
            let close_hdr = Arc::clone(&send_server_close_clone);
            async move {
                let (client_io, server_io) = duplex(16 * 1024);
                tokio::spawn(async move {
                    let svc = service_fn(move |_req: hyper::Request<Incoming>| {
                        let should_close = close_hdr.load(Ordering::SeqCst);
                        async move {
                            let mut builder = hyper::Response::builder().status(StatusCode::OK);
                            if should_close {
                                builder = builder.header(CONNECTION, "close");
                            }
                            Ok::<_, Infallible>(builder.body(ResBody::from("ok")).unwrap())
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(TokioIo::new(server_io), svc)
                        .await;
                });
                Ok::<DuplexStream, Error>(client_io)
            }
        };

        let key = normalize_socket_key(Path::new("/run/bounded.sock"));
        let pool = Arc::new(UnixConnPool::new(1, Duration::from_millis(40)));

        // Request with `Connection: close` bypasses checkin.
        let close_req = hyper::Request::builder()
            .method(Method::GET)
            .uri("http://unix/close")
            .header(CONNECTION, "close")
            .body(ReqBody::None)
            .unwrap();
        let close_res = execute_pooled_with(
            &pool,
            close_req,
            None,
            PathBuf::from("/run/bounded.sock"),
            "/close".to_owned(),
            &connector,
        )
        .await
        .unwrap();
        assert_eq!(read_body_bytes(close_res).await.as_ref(), b"ok");
        assert_eq!(pool.idle_count(&key), 0);

        // Response with `Connection: close` also bypasses checkin.
        send_server_close.store(true, Ordering::SeqCst);
        let res_close_req = hyper::Request::builder()
            .method(Method::GET)
            .uri("http://unix/res-close")
            .body(ReqBody::None)
            .unwrap();
        let res_close = execute_pooled_with(
            &pool,
            res_close_req,
            None,
            PathBuf::from("/run/bounded.sock"),
            "/res-close".to_owned(),
            &connector,
        )
        .await
        .unwrap();
        assert_eq!(read_body_bytes(res_close).await.as_ref(), b"ok");
        assert_eq!(pool.idle_count(&key), 0);
        send_server_close.store(false, Ordering::SeqCst);

        // Two concurrent requests finish -> pool retains at most `max_idle_per_socket` (1).
        let make_req = || {
            hyper::Request::builder()
                .method(Method::GET)
                .uri("http://unix/concurrent")
                .body(ReqBody::None)
                .unwrap()
        };
        let (r1, r2) = tokio::join!(
            execute_pooled_with(
                &pool,
                make_req(),
                None,
                PathBuf::from("/run/bounded.sock"),
                "/1".to_owned(),
                &connector,
            ),
            execute_pooled_with(
                &pool,
                make_req(),
                None,
                PathBuf::from("/run/bounded.sock"),
                "/2".to_owned(),
                &connector,
            ),
        );
        let _ = (read_body_bytes(r1.unwrap()).await, read_body_bytes(r2.unwrap()).await);
        assert_eq!(pool.idle_count(&key), 1);

        // Wait for idle TTL expiration -> next checkout dials a fresh connection.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(pool.idle_count(&key), 0);
    }

    #[tokio::test]
    async fn closed_pooled_connection_retries_idempotent_get_but_never_replays_aborted_post() {
        // Server 1 serves one response then closes after returning it (simulating idle close),
        // or aborts mid-request on the second request.
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_clone = Arc::clone(&connects);

        let connector = move |_path: PathBuf| {
            let conn_no = connects_clone.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                let (client_io, server_io) = duplex(16 * 1024);
                tokio::spawn(async move {
                    let req_in_conn = Arc::new(AtomicUsize::new(0));
                    let svc = service_fn(move |req: hyper::Request<Incoming>| {
                        let n = req_in_conn.fetch_add(1, Ordering::SeqCst) + 1;
                        async move {
                            if conn_no == 1 && n == 2 {
                                // Simulate abrupt upstream disconnect after accepting the 2nd request!
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::ConnectionReset,
                                    "simulated upstream reset",
                                ));
                            }
                            Ok::<_, std::io::Error>(hyper::Response::new(ResBody::from(format!(
                                "{}:conn={conn_no}",
                                req.method()
                            ))))
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(TokioIo::new(server_io), svc)
                        .await;
                });
                Ok::<DuplexStream, Error>(client_io)
            }
        };

        let pool = Arc::new(UnixConnPool::new(4, Duration::from_secs(30)));
        let sock = PathBuf::from("/run/retry.sock");

        // Warm up conn=1 into the idle pool.
        let warm = hyper::Request::builder()
            .method(Method::GET)
            .uri("http://unix/warm")
            .body(ReqBody::None)
            .unwrap();
        let warm_res = execute_pooled_with(&pool, warm, None, sock.clone(), "/warm".into(), &connector)
            .await
            .unwrap();
        assert_eq!(read_body_bytes(warm_res).await.as_ref(), b"GET:conn=1");

        // Idempotent GET on stale conn=1 fails in `send_request` -> transparently retries on conn=2!
        let get_req = hyper::Request::builder()
            .method(Method::GET)
            .uri("http://unix/idempotent")
            .body(ReqBody::None)
            .unwrap();
        let get_res = execute_pooled_with(
            &pool,
            get_req,
            None,
            sock.clone(),
            "/idempotent".into(),
            &connector,
        )
        .await
        .unwrap();
        assert_eq!(read_body_bytes(get_res).await.as_ref(), b"GET:conn=2");
        assert_eq!(connects.load(Ordering::SeqCst), 2);

        // Now test non-idempotent POST when `send_request` aborts mid-flight: MUST NOT replay!
        let post_connects = Arc::new(AtomicUsize::new(0));
        let post_connects_clone = Arc::clone(&post_connects);
        let post_attempts = Arc::new(AtomicUsize::new(0));
        let post_attempts_clone = Arc::clone(&post_attempts);

        let post_connector = move |_path: PathBuf| {
            let conn_no = post_connects_clone.fetch_add(1, Ordering::SeqCst) + 1;
            let attempts = Arc::clone(&post_attempts_clone);
            async move {
                let (client_io, server_io) = duplex(16 * 1024);
                tokio::spawn(async move {
                    let req_in_conn = Arc::new(AtomicUsize::new(0));
                    let svc = service_fn(move |req: hyper::Request<Incoming>| {
                        let n = req_in_conn.fetch_add(1, Ordering::SeqCst) + 1;
                        let attempts = Arc::clone(&attempts);
                        async move {
                            if req.method() == Method::POST {
                                attempts.fetch_add(1, Ordering::SeqCst);
                            }
                            if conn_no == 1 && n == 2 {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::ConnectionReset,
                                    "reset during POST",
                                ));
                            }
                            Ok::<_, std::io::Error>(hyper::Response::new(ResBody::from("ok")))
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(TokioIo::new(server_io), svc)
                        .await;
                });
                Ok::<DuplexStream, Error>(client_io)
            }
        };

        let post_pool = Arc::new(UnixConnPool::new(4, Duration::from_secs(30)));
        let warm_post_pool = hyper::Request::builder()
            .method(Method::GET)
            .uri("http://unix/warm")
            .body(ReqBody::None)
            .unwrap();
        let warm_res = execute_pooled_with(
            &post_pool,
            warm_post_pool,
            None,
            sock.clone(),
            "/warm".into(),
            &post_connector,
        )
        .await
        .unwrap();
        let _ = read_body_bytes(warm_res).await;

        let post_req = hyper::Request::builder()
            .method(Method::POST)
            .uri("http://unix/submit")
            .body(ReqBody::Once(Bytes::from_static(b"charge-card")))
            .unwrap();
        let post_err = execute_pooled_with(
            &post_pool,
            post_req,
            None,
            sock,
            "/submit".into(),
            &post_connector,
        )
        .await;
        assert!(post_err.is_err(), "aborted POST must not be replayed");
        assert_eq!(post_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(post_connects.load(Ordering::SeqCst), 1);

        // Conversely, if the idle pooled socket closed cleanly BEFORE `ready()` (untransmitted),
        // even a non-idempotent POST safely dials a fresh connection without losing its body.
        let idle_closed_connects = Arc::new(AtomicUsize::new(0));
        let idle_closed_connects_clone = Arc::clone(&idle_closed_connects);
        let idle_closed_connector = move |_path: PathBuf| {
            let conn_no = idle_closed_connects_clone.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                let (client_io, server_io) = duplex(16 * 1024);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: hyper::Request<Incoming>| async move {
                        let mut body = req.into_body();
                        let mut payload = Vec::new();
                        while let Some(frame) =
                            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
                        {
                            if let Ok(data) = frame.unwrap().into_data() {
                                payload.extend_from_slice(&data);
                            }
                        }
                        let text = String::from_utf8(payload).unwrap();
                        Ok::<_, Infallible>(hyper::Response::new(ResBody::from(format!(
                            "conn={conn_no}:{text}"
                        ))))
                    });
                    // Server 1 closes after 1 request even without `Connection: close` header,
                    // simulating an upstream idle timeout drop after response completion.
                    let mut builder = hyper::server::conn::http1::Builder::new();
                    builder.keep_alive(conn_no > 1);
                    let _ = builder.serve_connection(TokioIo::new(server_io), svc).await;
                });
                Ok::<DuplexStream, Error>(client_io)
            }
        };

        let idle_pool = Arc::new(UnixConnPool::new(4, Duration::from_secs(30)));
        let sock_idle = PathBuf::from("/run/idle-drop.sock");
        let r1 = execute_pooled_with(
            &idle_pool,
            hyper::Request::builder()
                .method(Method::GET)
                .uri("http://unix/first")
                .body(ReqBody::None)
                .unwrap(),
            None,
            sock_idle.clone(),
            "/first".into(),
            &idle_closed_connector,
        )
        .await
        .unwrap();
        let _ = read_body_bytes(r1).await;
        // Give the background hyper connection task a tick to observe EOF on conn=1.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        let untransmitted_post = execute_pooled_with(
            &idle_pool,
            hyper::Request::builder()
                .method(Method::POST)
                .uri("http://unix/create")
                .body(ReqBody::Once(Bytes::from_static(b"fresh-payload")))
                .unwrap(),
            None,
            sock_idle,
            "/create".into(),
            &idle_closed_connector,
        )
        .await
        .unwrap();
        assert_eq!(
            read_body_bytes(untransmitted_post).await.as_ref(),
            b"conn=2:fresh-payload"
        );
    }

    #[tokio::test]
    async fn pool_rejects_ntlm_and_negotiate_auth_before_connecting() {
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_clone = Arc::clone(&connects);
        let connector = move |_path: PathBuf| {
            connects_clone.fetch_add(1, Ordering::SeqCst);
            async move { Err::<DuplexStream, Error>(Error::other("must not dial")) }
        };
        let pool = Arc::new(UnixConnPool::default());
        for auth in ["NTLM token", "Negotiate token"] {
            let req = hyper::Request::builder()
                .method(Method::GET)
                .uri("http://unix/secret")
                .header("authorization", auth)
                .body(ReqBody::None)
                .unwrap();
            let res = execute_pooled_with(
                &pool,
                req,
                None,
                PathBuf::from("/run/auth.sock"),
                "/secret".into(),
                &connector,
            )
            .await
            .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(connects.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_proxy_creation() {
        let upstreams = vec!["http://unix:/var/run/my.sock"];
        let proxy = Proxy::new(upstreams, UnixSockClient);
        assert_eq!(proxy.upstreams().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn client_path_cannot_inject_unix_socket_path() {
        use salvo_core::prelude::*;
        use salvo_core::test::TestClient;

        for (upstream, expected) in [
            ("", StatusCode::BAD_REQUEST),
            ("http://localhost", StatusCode::BAD_GATEWAY),
            ("http://unix/var/run", StatusCode::BAD_GATEWAY),
        ] {
            let router =
                Router::with_path("{**rest}").goal(Proxy::new(upstream, UnixSockClient));
            let res = TestClient::get("http://local.example/var/run/docker.sock/x")
                .send(router)
                .await;
            assert_eq!(res.status_code, Some(expected), "upstream={upstream:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shared_pool_does_not_conflate_real_symlink_parent_dir_with_sibling_socket() {
        let directory = tempfile::tempdir().unwrap();
        let srv_dir = directory.path().join("s");
        let other_dir = directory.path().join("o");
        let other_child = other_dir.join("c");
        std::fs::create_dir_all(&srv_dir).unwrap();
        std::fs::create_dir_all(&other_child).unwrap();

        // `s/l -> ../o/c`, so `s/l/../a.sock` resolves in the kernel to `o/a.sock`,
        // whereas lexical `..` popping would have collided with `s/a.sock`.
        let link_path = srv_dir.join("l");
        std::os::unix::fs::symlink(&other_child, &link_path).unwrap();

        let other_sock = other_dir.join("a.sock");
        let srv_sock = srv_dir.join("a.sock");
        let via_symlink_parent = link_path.join("..").join("a.sock");

        let spawn_backend = |sock: PathBuf, label: &'static str| {
            let listener = tokio::net::UnixListener::bind(sock).unwrap();
            let accepted = Arc::new(AtomicUsize::new(0));
            let accepted_clone = Arc::clone(&accepted);
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let conn_id = accepted_clone.fetch_add(1, Ordering::SeqCst) + 1;
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: hyper::Request<Incoming>| async move {
                            let body = format!("{label}:conn={conn_id}:{}", req.uri().path());
                            Ok::<_, Infallible>(hyper::Response::new(ResBody::from(body)))
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .keep_alive(true)
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });
            (accepted, handle)
        };

        let (other_accepted, other_task) = spawn_backend(other_sock, "other");
        let (srv_accepted, srv_task) = spawn_backend(srv_sock.clone(), "srv");

        let shared_pool = Arc::new(UnixConnPool::new(8, Duration::from_secs(30)));
        for step in ["/first", "/second"] {
            let req_other = hyper::Request::builder()
                .method(Method::GET)
                .uri("http://unix/")
                .body(ReqBody::None)
                .unwrap();
            let res_other = execute_pooled_with(
                &shared_pool,
                req_other,
                None,
                via_symlink_parent.clone(),
                step.to_owned(),
                connect_unix_stream,
            )
            .await
            .unwrap();
            assert_eq!(
                std::str::from_utf8(&read_body_bytes(res_other).await).unwrap(),
                format!("other:conn=1:{step}")
            );

            let req_srv = hyper::Request::builder()
                .method(Method::GET)
                .uri("http://unix/")
                .body(ReqBody::None)
                .unwrap();
            let res_srv = execute_pooled_with(
                &shared_pool,
                req_srv,
                None,
                srv_sock.clone(),
                step.to_owned(),
                connect_unix_stream,
            )
            .await
            .unwrap();
            assert_eq!(
                std::str::from_utf8(&read_body_bytes(res_srv).await).unwrap(),
                format!("srv:conn=1:{step}")
            );
        }

        assert_eq!(other_accepted.load(Ordering::SeqCst), 1);
        assert_eq!(srv_accepted.load(Ordering::SeqCst), 1);
        other_task.abort();
        srv_task.abort();
    }

    #[tokio::test]
    async fn pool_returns_keep_alive_connection_after_chunked_response_with_trailers() {
        for forward_trailers in [false, true] {
            let connects = Arc::new(AtomicUsize::new(0));
            let connects_clone = Arc::clone(&connects);

            let connector = move |_path: PathBuf| {
                let count = connects_clone.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    let (client_io, server_io) = duplex(16 * 1024);
                    tokio::spawn(async move {
                        let svc = service_fn(move |_req: hyper::Request<Incoming>| async move {
                            let (mut tx, body) = ResBody::channel();
                            tokio::spawn(async move {
                                tx.send_data(Bytes::from(format!("chunk-conn-{count}")))
                                    .await
                                    .unwrap();
                                let mut trailers = HeaderMap::new();
                                trailers.insert("x-checksum", "ok".parse().unwrap());
                                trailers.insert("set-cookie", "evil=1".parse().unwrap());
                                tx.send_trailers(trailers).await.unwrap();
                            });
                            Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .header("trailer", "x-checksum, set-cookie")
                                    .body(body)
                                    .unwrap(),
                            )
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .keep_alive(true)
                            .serve_connection(TokioIo::new(server_io), svc)
                            .await;
                    });
                    Ok::<DuplexStream, Error>(client_io)
                }
            };

            let pool = Arc::new(UnixConnPool::new(4, Duration::from_secs(30)));
            let socket_path = PathBuf::from("/var/run/trailer-pool.sock");
            let pool_key = normalize_socket_key(&socket_path);

            for expected_body in ["chunk-conn-1", "chunk-conn-1"] {
                let req = hyper::Request::builder()
                    .method(Method::GET)
                    .uri("http://unix/")
                    .header("te", "trailers")
                    .body(ReqBody::None)
                    .unwrap();
                let res = execute_pooled_with(
                    &pool,
                    req,
                    None,
                    socket_path.clone(),
                    "/stream".to_owned(),
                    &connector,
                )
                .await
                .unwrap();

                let mut body = crate::wrap_res_body_for_trailers(
                    res.into_body(),
                    forward_trailers,
                    Vec::new(),
                );
                let mut data = Vec::new();
                let mut saw_trailers = None;
                while let Some(frame) =
                    std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
                {
                    let frame = frame.unwrap();
                    if frame.is_trailers() {
                        saw_trailers = frame.into_trailers().ok();
                        // Mimic hyper's HTTP/1.1 dispatcher dropping the body immediately
                        // after receiving the final trailer frame without polling for `None`.
                        break;
                    }
                    if let Ok(chunk) = frame.into_data() {
                        data.extend_from_slice(&chunk);
                    }
                }
                drop(body);

                assert_eq!(std::str::from_utf8(&data).unwrap(), expected_body);
                if forward_trailers {
                    let trailers = saw_trailers.expect("expected sanitized trailers");
                    assert_eq!(trailers.get("x-checksum").unwrap(), "ok");
                    assert!(!trailers.contains_key("set-cookie"));
                } else {
                    assert!(saw_trailers.is_none(), "trailers must be stripped");
                }
                assert_eq!(
                    pool.idle_count(&pool_key),
                    1,
                    "connection must return to idle pool (forward_trailers={forward_trailers})"
                );
            }
            assert_eq!(connects.load(Ordering::SeqCst), 1);
        }
    }
}
