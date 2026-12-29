//! Adapters for [`tower::Layer`](https://docs.rs/tower/latest/tower/trait.Layer.html) and
//! [`tower::Service`](https://docs.rs/tower/latest/tower/trait.Service.html).
//!
//! For an MCP server built with the official Rust SDK (`rmcp`), see the
//! [Streamable HTTP example](https://github.com/salvo-rs/salvo/tree/main/examples/mcp).
//!
//! # Example
//!
//! ```no_run
//! use salvo_core::prelude::*;
//! use salvo_extra::tower_compat::*;
//! use tokio::time::Duration;
//! use tower::limit::RateLimitLayer;
//!
//! #[handler]
//! async fn hello() -> &'static str {
//!     "Hello World"
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let limit = RateLimitLayer::new(5, Duration::from_secs(30)).compat();
//!     let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
//!     let router = Router::new().hoop(limit).get(hello);
//!     Server::new(acceptor).serve(router).await;
//! }
//! ```
use std::error::Error as StdError;
use std::fmt::{self, Debug, Formatter};
use std::io::Error as IoError;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};

use futures_util::future::{BoxFuture, FutureExt, ready};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes};
use salvo_core::http::{ReqBody, ResBody, StatusError};
use salvo_core::{Depot, FlowCtrl, Handler, Request, Response, async_trait, hyper};
use tokio::sync::oneshot;
use tower::buffer::Buffer;
use tower::{Layer, Service, ServiceExt};

/// Trait for tower service compat.
pub trait TowerServiceCompat<QB, SB, E, Fut> {
    /// Converts a tower service to a salvo handler.
    fn compat(self) -> TowerServiceHandler<Self, QB>
    where
        Self: Sized,
    {
        TowerServiceHandler(self, PhantomData)
    }
}

impl<T, QB, SB, E, Fut> TowerServiceCompat<QB, SB, E, Fut> for T
where
    QB: From<ReqBody> + Send + Sync + 'static,
    SB: Body + Send + Sync + 'static,
    SB::Data: Into<Bytes> + Send + fmt::Debug + 'static,
    SB::Error: StdError + Send + Sync + 'static,
    E: StdError + Send + Sync + 'static,
    T: Service<hyper::Request<ReqBody>, Response = hyper::Response<SB>, Future = Fut>
        + Clone
        + Send
        + Sync
        + 'static,
    Fut: Future<Output = Result<hyper::Response<SB>, E>> + Send + 'static,
{
}

/// Tower service compat handler.
pub struct TowerServiceHandler<Svc, QB>(Svc, PhantomData<QB>);
impl<Svc, QB> Debug for TowerServiceHandler<Svc, QB> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TowerServiceHandler").finish()
    }
}

#[inline]
fn box_res_body<SB>(body: SB) -> ResBody
where
    SB: Body + Send + Sync + 'static,
    SB::Data: Into<Bytes> + Send + fmt::Debug + 'static,
    SB::Error: StdError + Send + Sync + 'static,
{
    ResBody::Boxed(Box::pin(
        body.map_frame(|f| f.map_data(|data| data.into()))
            .map_err(|e| e.into()),
    ))
}

#[inline]
fn into_res_body<SB>(body: SB) -> ResBody
where
    SB: Body + Send + Sync + 'static,
    SB::Data: Into<Bytes> + Send + fmt::Debug + 'static,
    SB::Error: StdError + Send + Sync + 'static,
{
    let mut slot = Some(body);
    if let Some(res_body) = (&mut slot as &mut dyn std::any::Any)
        .downcast_mut::<Option<ResBody>>()
        .and_then(Option::take)
    {
        return res_body;
    }
    box_res_body(slot.expect("body was not taken"))
}

#[async_trait]
impl<Svc, QB, SB, E, Fut> Handler for TowerServiceHandler<Svc, QB>
where
    QB: TryFrom<ReqBody> + Body + Send + Sync + 'static,
    <QB as TryFrom<ReqBody>>::Error: StdError + Send + Sync + 'static,
    SB: Body + Send + Sync + 'static,
    SB::Data: Into<Bytes> + Send + fmt::Debug + 'static,
    SB::Error: StdError + Send + Sync + 'static,
    E: StdError + Send + Sync + 'static,
    Svc: Service<hyper::Request<QB>, Response = hyper::Response<SB>, Future = Fut>
        + Send
        + Sync
        + Clone
        + 'static,
    Svc::Error: StdError + Send + Sync + 'static,
    Fut: Future<Output = Result<hyper::Response<SB>, E>> + Send + 'static,
{
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let mut svc = self.0.clone();
        if svc.ready().await.is_err() {
            tracing::error!("tower service not ready");
            res.render(StatusError::internal_server_error().cause("tower service not ready"));
            return;
        }
        // Both Tower and the outer Salvo flow need the original metadata. Keep
        // the outer extensions even if body conversion fails or the call is
        // cancelled; the one-shot body remains owned by Tower.
        let extensions = req.extensions().clone();
        let stripped = req.strip_to_hyper::<QB>();
        *req.extensions_mut() = extensions;
        let Ok(hyper_req) = stripped else {
            tracing::error!("strip request to hyper failed");
            res.render(StatusError::internal_server_error().cause("strip request to hyper failed"));
            return;
        };

        let hyper_res = match svc.call(hyper_req).await {
            Ok(hyper_res) => hyper_res,
            Err(e) => {
                tracing::error!(error = ?e, "call tower service failed: {e}");
                res.render(
                    StatusError::internal_server_error()
                        .cause(format!("call tower service failed: {e}")),
                );
                return;
            }
        }
        .map(box_res_body);

        res.merge_hyper(hyper_res);
    }
}

struct FlowCall {
    request: hyper::Request<ReqBody>,
    response: oneshot::Sender<hyper::Response<ResBody>>,
    span: tracing::Span,
}

type FlowCallSender = Arc<Mutex<Option<oneshot::Sender<FlowCall>>>>;

const REPRESENTATION_HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "content-encoding",
    "content-range",
    "content-disposition",
    "etag",
    "last-modified",
    "digest",
    "content-digest",
    "repr-digest",
    "transfer-encoding",
    "trailer",
];

// Request extensions may be cloned or retained by Tower. The sender is a
// single-use capability, and closing it also invalidates those retained copies.
struct CloseFlowCall(FlowCallSender);

impl Drop for CloseFlowCall {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

// Restore non-empty request extensions onto `Request` if `TowerLayerHandler::handle`
// exits early (body conversion failure, short-circuit response, service error, or
// future cancellation) before `drive_inner_call` merges `hyper_req` back into `Request`.
struct RestoreExtensions<'a> {
    req: &'a mut Request,
    backup: Option<hyper::http::Extensions>,
}

impl RestoreExtensions<'_> {
    fn new(req: &mut Request) -> RestoreExtensions<'_> {
        let backup = (!req.extensions().is_empty()).then(|| req.extensions().clone());
        RestoreExtensions { req, backup }
    }

    fn strip<QB>(&mut self) -> Result<hyper::Request<QB>, salvo_core::Error>
    where
        QB: TryFrom<ReqBody>,
        <QB as TryFrom<ReqBody>>::Error: StdError + Send + Sync + 'static,
    {
        self.req.strip_to_hyper::<QB>()
    }

    fn merge_inner(&mut self, hyper_req: hyper::Request<ReqBody>) -> &mut Request {
        self.req.merge_hyper(hyper_req);
        self.backup = None;
        self.req
    }
}

impl Drop for RestoreExtensions<'_> {
    fn drop(&mut self) {
        if let Some(extensions) = self.backup.take() {
            *self.req.extensions_mut() = extensions;
        }
    }
}

async fn drive_inner_call(
    call: oneshot::Receiver<FlowCall>,
    req_guard: &mut RestoreExtensions<'_>,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
    response_sent: &mut bool,
) {
    if let Ok(FlowCall {
        request,
        mut response,
        span,
    }) = call.await
    {
        // A layer may poll its inner future once and then abandon it while
        // preparing a fallback. Do not run an abandoned downstream flow.
        if response.is_closed() {
            std::future::pending::<()>().await;
        }
        let req = req_guard.merge_inner(request);
        let completed = tokio::select! {
            _ = tracing::Instrument::instrument(ctrl.call_next(req, depot, res), span) => true,
            _ = response.closed() => false,
        };
        if !completed {
            std::future::pending::<()>().await;
        }
        let hyper_response = res.strip_to_hyper();
        // Keep the serialized policy/cookie headers for an error returned by
        // Tower after it consumes the response. Successful Tower responses are
        // authoritative, including any headers the layer deliberately removes.
        *res.headers_mut() = hyper_response.headers().clone();
        for name in REPRESENTATION_HEADERS {
            res.headers_mut().remove(*name);
        }
        *response_sent = true;
        let _ = response.send(hyper_response);
    }
    // Only the Tower response completes the adapter. In particular, sending
    // the inner response must not cancel Tower before it can process it.
    std::future::pending::<()>().await;
}

#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct FlowCtrlService;
impl Service<hyper::Request<ReqBody>> for FlowCtrlService {
    type Response = hyper::Response<ResBody>;
    type Error = IoError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut hyper_req: hyper::Request<ReqBody>) -> Self::Future {
        let sender = hyper_req.extensions_mut().remove::<FlowCallSender>();
        let Some(sender) = sender else {
            return ready(Err(IoError::other(
                "Salvo flow sender is missing from request extensions",
            )))
            .boxed();
        };
        let sender = sender.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(sender) = sender else {
            return ready(Err(IoError::other(
                "Salvo flow is already running or has ended",
            )))
            .boxed();
        };
        Box::pin(async move {
            let (response, receiver) = oneshot::channel();
            sender
                .send(FlowCall {
                    request: hyper_req,
                    response,
                    span: tracing::Span::current(),
                })
                .map_err(|_| IoError::other("Salvo flow has ended"))?;
            receiver
                .await
                .map_err(|_| IoError::other("Salvo flow was cancelled"))
        })
    }
}

const DEFAULT_BUFFER_SIZE: usize = 32;

/// Trait for tower layer compat.
pub trait TowerLayerCompat {
    /// Converts a tower layer to a salvo handler using the default buffer size (32).
    ///
    /// The layer may call its inner Salvo flow once. Downstream handlers run
    /// in the owning request task; if the layer returns early or is cancelled,
    /// any pending inner call is cancelled without taking request/depot state
    /// away from upstream middleware. Retaining or cloning a Tower request
    /// does not allow the Salvo flow to be replayed.
    fn compat<QB>(self) -> TowerLayerHandler<Self::Service, QB>
    where
        QB: TryFrom<ReqBody> + Body + Send + Sync + 'static,
        <QB as TryFrom<ReqBody>>::Error: StdError + Send + Sync + 'static,
        Self: Layer<FlowCtrlService> + Sized,
        Self::Service: tower::Service<hyper::Request<QB>> + Sync + Send + 'static,
        <Self::Service as Service<hyper::Request<QB>>>::Future: Send,
        <Self::Service as Service<hyper::Request<QB>>>::Error: StdError + Send + Sync,
    {
        self.compat_with_capacity(DEFAULT_BUFFER_SIZE)
    }

    /// Converts a tower layer to a salvo handler with a custom [`Buffer`] channel capacity.
    ///
    /// A `buffer_size` of `0` is clamped to `1`.
    fn compat_with_capacity<QB>(self, buffer_size: usize) -> TowerLayerHandler<Self::Service, QB>
    where
        QB: TryFrom<ReqBody> + Body + Send + Sync + 'static,
        <QB as TryFrom<ReqBody>>::Error: StdError + Send + Sync + 'static,
        Self: Layer<FlowCtrlService> + Sized,
        Self::Service: tower::Service<hyper::Request<QB>> + Sync + Send + 'static,
        <Self::Service as Service<hyper::Request<QB>>>::Future: Send,
        <Self::Service as Service<hyper::Request<QB>>>::Error: StdError + Send + Sync,
    {
        let buffer_size = buffer_size.max(1);
        TowerLayerHandler {
            shards: vec![RwLock::new(BufferSlot {
                generation: 0,
                buffer: Buffer::new(self.layer(FlowCtrlService), buffer_size),
            })],
            next_shard: AtomicUsize::new(0),
            buffer_size,
            factory: None,
        }
    }

    /// Converts a cloneable tower layer into a sharded, self-healing salvo handler.
    ///
    /// Creates `shards` independent [`Buffer`] workers (each with capacity `buffer_size`,
    /// both clamped to at least `1`) to distribute contention across concurrent requests,
    /// and automatically respawns a shard's worker from `self.clone()` if an inner
    /// `poll_ready` error terminates that [`Buffer`] worker.
    fn compat_sharded<QB>(
        self,
        shards: usize,
        buffer_size: usize,
    ) -> TowerLayerHandler<Self::Service, QB>
    where
        QB: TryFrom<ReqBody> + Body + Send + Sync + 'static,
        <QB as TryFrom<ReqBody>>::Error: StdError + Send + Sync + 'static,
        Self: Layer<FlowCtrlService> + Clone + Send + Sync + Sized + 'static,
        Self::Service: tower::Service<hyper::Request<QB>> + Sync + Send + 'static,
        <Self::Service as Service<hyper::Request<QB>>>::Future: Send,
        <Self::Service as Service<hyper::Request<QB>>>::Error: StdError + Send + Sync,
    {
        let shards_count = shards.max(1);
        let buffer_size = buffer_size.max(1);
        let mut slots = Vec::with_capacity(shards_count);
        for _ in 0..shards_count {
            slots.push(RwLock::new(BufferSlot {
                generation: 0,
                buffer: Buffer::new(self.clone().layer(FlowCtrlService), buffer_size),
            }));
        }
        TowerLayerHandler {
            shards: slots,
            next_shard: AtomicUsize::new(0),
            buffer_size,
            factory: Some(Box::new(move |cap| {
                Buffer::new(self.clone().layer(FlowCtrlService), cap)
            })),
        }
    }
}

impl<T> TowerLayerCompat for T where T: Layer<FlowCtrlService> + Send + Sync + Sized + 'static {}

struct BufferSlot<Svc: Service<hyper::Request<QB>>, QB> {
    generation: u64,
    buffer: Buffer<hyper::Request<QB>, Svc::Future>,
}

type BufferFactory<Svc, QB> = Box<
    dyn Fn(usize) -> Buffer<hyper::Request<QB>, <Svc as Service<hyper::Request<QB>>>::Future>
        + Send
        + Sync,
>;

/// Tower service compat handler.
pub struct TowerLayerHandler<Svc: Service<hyper::Request<QB>>, QB> {
    shards: Vec<RwLock<BufferSlot<Svc, QB>>>,
    next_shard: AtomicUsize,
    buffer_size: usize,
    factory: Option<BufferFactory<Svc, QB>>,
}
impl<Svc: Service<hyper::Request<QB>>, QB> Debug for TowerLayerHandler<Svc, QB> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TowerLayerHandler")
            .field("shards", &self.shards.len())
            .field("buffer_size", &self.buffer_size)
            .field("self_healing", &self.factory.is_some())
            .finish()
    }
}

impl<Svc, QB> TowerLayerHandler<Svc, QB>
where
    QB: Send + 'static,
    Svc: Service<hyper::Request<QB>>,
    Svc::Future: Send + 'static,
{
    fn acquire_shard(&self) -> (usize, u64, Buffer<hyper::Request<QB>, Svc::Future>) {
        let index = if self.shards.len() <= 1 {
            0
        } else {
            self.next_shard.fetch_add(1, Ordering::Relaxed) % self.shards.len()
        };
        let guard = self.shards[index]
            .read()
            .unwrap_or_else(|error| error.into_inner());
        (index, guard.generation, guard.buffer.clone())
    }

    fn respawn_shard(
        &self,
        index: usize,
        failed_generation: u64,
    ) -> Option<Buffer<hyper::Request<QB>, Svc::Future>> {
        let factory = self.factory.as_ref()?;
        let mut guard = self.shards[index]
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if guard.generation == failed_generation {
            guard.generation = guard.generation.wrapping_add(1);
            guard.buffer = factory(self.buffer_size);
        }
        Some(guard.buffer.clone())
    }
}

#[async_trait]
impl<Svc, QB, SB, E> Handler for TowerLayerHandler<Svc, QB>
where
    QB: TryFrom<ReqBody> + Body + Send + Sync + 'static,
    <QB as TryFrom<ReqBody>>::Error: StdError + Send + Sync + 'static,
    SB: Body + Send + Sync + 'static,
    SB::Data: Into<Bytes> + Send + fmt::Debug + 'static,
    SB::Error: StdError + Send + Sync + 'static,
    E: StdError + Send + Sync + 'static,
    Svc: Service<hyper::Request<QB>, Response = hyper::Response<SB>> + Send + 'static,
    Svc::Future: Future<Output = Result<hyper::Response<SB>, E>> + Send + 'static,
    Svc::Error: StdError + Send + Sync,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        let (shard_idx, generation, mut svc) = self.acquire_shard();
        if let Err(err) = svc.ready().await {
            let was_closed = err.downcast_ref::<tower::buffer::error::Closed>().is_some();
            if let Some(mut rebuilt) = self.respawn_shard(shard_idx, generation) {
                if was_closed && rebuilt.ready().await.is_ok() {
                    svc = rebuilt;
                } else {
                    tracing::error!("tower service not ready");
                    res.render(
                        StatusError::internal_server_error().cause("tower service not ready"),
                    );
                    return;
                }
            } else {
                tracing::error!("tower service not ready");
                res.render(StatusError::internal_server_error().cause("tower service not ready"));
                return;
            }
        }

        // `strip_to_hyper` moves `req.extensions` into `hyper_req`. Snapshot
        // non-empty extensions (zero allocation when empty) and restore them on
        // drop unless `drive_inner_call` merges `hyper_req` back into `req`.
        let mut req_guard = RestoreExtensions::new(req);
        let Ok(mut hyper_req) = req_guard.strip::<QB>() else {
            tracing::error!("strip request to hyper failed");
            res.render(StatusError::internal_server_error().cause("strip request to hyper failed"));
            return;
        };
        // Keep request metadata available if the Tower service never calls its
        // inner Salvo flow. The body remains owned by Tower and is not replayed.
        let (sender, receiver) = oneshot::channel();
        let sender = Arc::new(Mutex::new(Some(sender)));
        hyper_req.extensions_mut().insert(sender.clone());
        let _close = CloseFlowCall(sender);
        let mut response_sent = false;
        // Salvo state stays borrowed by this adapter. Even a Tower layer that
        // retains an actively polled inner future cannot take ownership of it.
        // Completion or cancellation drops the driver and releases those borrows.
        let result = {
            tokio::select! {
                result = svc.call(hyper_req) => result,
                _ = drive_inner_call(receiver, &mut req_guard, depot, res, ctrl, &mut response_sent) => unreachable!(),
            }
        };
        ctrl.skip_rest();
        let mut hyper_res = match result {
            Ok(hyper_res) => hyper_res,
            Err(e) => {
                if e.downcast_ref::<tower::buffer::error::Closed>().is_some()
                    || e.downcast_ref::<tower::buffer::error::ServiceError>()
                        .is_some()
                {
                    let _ = self.respawn_shard(shard_idx, generation);
                }
                tracing::error!(error = ?e, "call tower service failed: {e}");
                res.render(
                    StatusError::internal_server_error()
                        .cause(format!("call tower service failed: {e}")),
                );
                return;
            }
        }
        .map(|body| {
            if response_sent {
                into_res_body(body)
            } else {
                box_res_body(body)
            }
        });
        // A short-circuiting layer has not serialized the prepared Salvo
        // response. Preserve its headers unless Tower explicitly replaced them;
        // Set-Cookie is additive. After a normal inner response, the returned
        // Tower headers are authoritative and the backup headers are discarded.
        for name in res.headers().keys().filter(|_| !response_sent) {
            if REPRESENTATION_HEADERS.contains(&name.as_str()) {
                continue;
            }
            if name == salvo_core::http::header::SET_COOKIE
                || !hyper_res.headers().contains_key(name)
            {
                for value in res.headers().get_all(name) {
                    hyper_res.headers_mut().append(name.clone(), value.clone());
                }
            }
        }

        res.merge_hyper(hyper_res);
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Ready, ready};
    use std::io;

    use http_body_util::Full;
    use salvo_core::http::{ResBody, StatusCode};
    use salvo_core::test::{ResponseExt, TestClient};
    use salvo_core::{Router, handler};

    use super::*;

    #[tokio::test]
    async fn tower_service_preserves_outer_extensions_on_success_and_error() {
        for fail in [false, true] {
            let service = tower::service_fn(move |req: hyper::Request<ReqBody>| {
                assert_eq!(req.extensions().get::<u32>(), Some(&42));
                ready(if fail {
                    Err(io::Error::other("upstream failed"))
                } else {
                    Ok(hyper::Response::new(ResBody::from("upstream")))
                })
            })
            .compat();
            let mut req = Request::new();
            req.extensions_mut().insert(42_u32);
            let mut res = Response::new();
            service
                .handle(&mut req, &mut Depot::new(), &mut res, &mut FlowCtrl::new(vec![]))
                .await;
            assert_eq!(req.extensions().get::<u32>(), Some(&42));
            if fail {
                assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
            } else {
                assert_eq!(res.take_string().await.unwrap(), "upstream");
            }
        }
    }

    #[tokio::test]
    async fn tower_service_cancellation_preserves_outer_extensions() {
        let service = tower::service_fn(|req: hyper::Request<ReqBody>| async move {
            assert_eq!(req.extensions().get::<u32>(), Some(&42));
            std::future::pending::<Result<hyper::Response<ResBody>, io::Error>>().await
        })
        .compat();
        let mut req = Request::new();
        req.extensions_mut().insert(42_u32);
        let mut res = Response::new();
        let mut depot = Depot::new();
        let mut ctrl = FlowCtrl::new(vec![]);
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            service.handle(&mut req, &mut depot, &mut res, &mut ctrl),
        ).await.is_err());
        assert_eq!(req.extensions().get::<u32>(), Some(&42));
    }

    #[tokio::test]
    async fn tower_service_body_conversion_error_preserves_outer_extensions() {
        let service = TowerServiceHandler::<_, RejectBody>(
            tower::service_fn(|_: hyper::Request<RejectBody>| {
                ready(Ok::<_, io::Error>(hyper::Response::new(ResBody::None)))
            }),
            PhantomData,
        );
        let mut req = Request::new();
        req.extensions_mut().insert(42_u32);
        let mut res = Response::new();
        service
            .handle(&mut req, &mut Depot::new(), &mut res, &mut FlowCtrl::new(vec![]))
            .await;
        assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
        assert_eq!(req.extensions().get::<u32>(), Some(&42));
    }

    fn short_circuit(
        error: bool,
        retained: Arc<std::sync::Mutex<Option<hyper::Request<ReqBody>>>>,
    ) -> impl Handler {
        tower::layer::layer_fn(move |_| {
            let retained = retained.clone();
            tower::service_fn(move |request: hyper::Request<ReqBody>| {
                *retained.lock().unwrap() = Some(request);
                ready(if error {
                    Err(io::Error::other("rejected"))
                } else {
                    Ok(hyper::Response::new(ResBody::from("short response")))
                })
            })
        })
        .compat()
    }

    #[tokio::test]
    async fn tower_short_circuit_preserves_head_and_outer_context() {
        #[handler]
        async fn probe(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            depot.insert("marker", 42_u32);
            res.add_header("x-prepared", "preserved", true).unwrap();
            res.add_header("set-cookie", "prepared=present", false)
                .unwrap();
            res.add_header("content-length", "9999", true).unwrap();
            ctrl.conn().graceful_shutdown();
            ctrl.call_next(req, depot, res).await;
            assert_eq!(req.method(), salvo_core::http::Method::HEAD);
            assert_eq!(req.uri().path(), "/original");
            assert_eq!(
                req.header::<String>("x-original").as_deref(),
                Some("present")
            );
            assert_eq!(depot.get::<u32>("marker").ok().copied(), Some(42));
            assert!(ctrl.conn().is_graceful_shutdown());
        }
        #[handler]
        async fn unreachable_goal() {
            panic!("short circuit must skip the goal");
        }
        let retained = Arc::default();
        let router = Router::with_path("original")
            .hoop(probe)
            .hoop(short_circuit(false, retained))
            .head(unreachable_goal);
        let mut response = TestClient::head("http://localhost/original")
            .add_header("x-original", "present", true)
            .send(router)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.headers().get("x-prepared").unwrap(), "preserved");
        assert_eq!(
            response.headers().get("set-cookie").unwrap(),
            "prepared=present"
        );
        assert!(response.headers().get("content-length").is_none());
        assert!(response.take_bytes(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn tower_call_error_preserves_context_for_catcher() {
        #[handler]
        async fn marker(depot: &mut Depot) {
            depot.insert("marker", 42_u32);
        }
        #[handler]
        async fn catch(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            assert_eq!(req.uri().path(), "/original");
            assert_eq!(depot.get::<u32>("marker").ok().copied(), Some(42));
            res.render("caught original request");
            ctrl.skip_rest();
        }
        let retained = Arc::default();
        let router = Router::with_path("original")
            .hoop(marker)
            .hoop(short_circuit(true, retained))
            .goal(marker);
        let service = salvo_core::Service::new(router)
            .catcher(salvo_core::catcher::Catcher::default().hoop(catch));
        let mut response = TestClient::get("http://localhost/original")
            .send(&service)
            .await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(
            response.take_string().await.unwrap(),
            "caught original request"
        );
    }

    #[tokio::test]
    async fn tower_cancellation_recovers_context_while_request_is_retained() {
        let retained = Arc::new(std::sync::Mutex::new(None));
        let entered = Arc::new(tokio::sync::Notify::new());
        let layer = {
            let retained = retained.clone();
            let entered = entered.clone();
            tower::layer::layer_fn(move |_| {
                let retained = retained.clone();
                let entered = entered.clone();
                tower::service_fn(move |request: hyper::Request<ReqBody>| {
                    *retained.lock().unwrap() = Some(request);
                    entered.notify_one();
                    std::future::pending::<Result<hyper::Response<ResBody>, io::Error>>()
                })
            })
            .compat()
        };
        let mut req = Request::new();
        req.set_uri("/retained".parse().unwrap());
        let mut depot = Depot::new();
        depot.insert("marker", 42_u32);
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![]);
        ctrl.conn().graceful_shutdown();
        {
            let handle = layer.handle(&mut req, &mut depot, &mut res, &mut ctrl);
            tokio::pin!(handle);
            tokio::select! {
                _ = &mut handle => panic!("retaining service must remain pending"),
                _ = entered.notified() => {},
            }
        }
        assert_eq!(req.uri().path(), "/retained");
        assert_eq!(depot.get::<u32>("marker").ok().copied(), Some(42));
        assert!(ctrl.conn().is_graceful_shutdown());
        assert!(retained.lock().unwrap().is_some());
        // A retained Tower request cannot execute the abandoned Salvo flow later.
        let request = retained.lock().unwrap().take().unwrap();
        assert!(FlowCtrlService.call(request).await.is_err());
    }

    #[tokio::test]
    async fn tower_response_extensions_are_not_required_for_recovery() {
        #[handler]
        async fn inner_goal(req: &mut Request, depot: &mut Depot) -> &'static str {
            assert_eq!(req.uri().path(), "/original");
            depot.insert("inner", true);
            "inner response"
        }
        #[handler]
        async fn outer(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            res.add_header("x-removed", "prepared", true).unwrap();
            res.add_header("set-cookie", "prepared=present", true)
                .unwrap();
            ctrl.call_next(req, depot, res).await;
            assert_eq!(req.uri().path(), "/original");
            assert_eq!(depot.get::<bool>("inner").ok().copied(), Some(true));
        }
        let layer = tower::layer::layer_fn(|mut inner: FlowCtrlService| {
            tower::service_fn(move |request: hyper::Request<ReqBody>| {
                let retained_extensions = request.extensions().clone();
                let response = inner.call(request);
                async move {
                    let mut response = response.await?;
                    response.extensions_mut().clear();
                    response.headers_mut().remove("x-removed");
                    drop(retained_extensions);
                    Ok::<_, io::Error>(response)
                }
            })
        });
        let router = Router::with_path("original")
            .hoop(outer)
            .hoop(layer.compat())
            .get(inner_goal);
        let mut response = TestClient::get("http://localhost/original")
            .send(router)
            .await;
        assert!(!response.headers().contains_key("x-removed"));
        assert_eq!(response.headers().get_all("set-cookie").iter().count(), 1);
        assert_eq!(response.take_string().await.unwrap(), "inner response");
    }

    #[tokio::test]
    async fn tower_error_after_inner_preserves_policy_and_cookie_headers() {
        #[handler]
        async fn prepare(res: &mut Response) {
            res.add_header("x-policy", "prepared", true).unwrap();
            res.add_header("set-cookie", "prepared=present", true)
                .unwrap();
            res.add_header("transfer-encoding", "chunked", true)
                .unwrap();
            res.add_header("trailer", "digest", true).unwrap();
        }
        #[handler]
        async fn goal() -> &'static str {
            "discarded inner response"
        }
        let layer = tower::layer::layer_fn(|mut inner: FlowCtrlService| {
            tower::service_fn(move |request: hyper::Request<ReqBody>| {
                let response = inner.call(request);
                async move {
                    drop(response.await?);
                    Err::<hyper::Response<ResBody>, _>(io::Error::other("post-processing failed"))
                }
            })
        });
        let router = Router::new().hoop(prepare).hoop(layer.compat()).get(goal);
        let response = TestClient::get("http://localhost/").send(router).await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(response.headers().get("x-policy").unwrap(), "prepared");
        assert!(!response.headers().contains_key("transfer-encoding"));
        assert!(!response.headers().contains_key("trailer"));
        assert_eq!(
            response.headers().get("set-cookie").unwrap(),
            "prepared=present"
        );
    }

    #[tokio::test]
    async fn tower_cancellation_after_inner_entry_recovers_context() {
        #[handler]
        async fn pending(req: &mut Request, depot: &mut Depot) {
            req.set_uri("/inner".parse().unwrap());
            depot.insert("inner", true);
            std::future::pending::<()>().await;
        }
        let layer = tower::layer::layer_fn(|inner: FlowCtrlService| inner).compat();
        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![Arc::new(pending)]);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(10),
                layer.handle(&mut req, &mut depot, &mut res, &mut ctrl)
            )
            .await
            .is_err()
        );
        assert_eq!(req.uri().path(), "/inner");
        assert_eq!(depot.get::<bool>("inner").ok().copied(), Some(true));
    }

    #[derive(Debug)]
    struct MarkAndWait(Arc<tokio::sync::Notify>);

    #[async_trait]
    impl Handler for MarkAndWait {
        async fn handle(
            &self,
            req: &mut Request,
            depot: &mut Depot,
            _: &mut Response,
            _: &mut FlowCtrl,
        ) {
            req.set_uri("/entered".parse().unwrap());
            depot.insert("inner", true);
            self.0.notify_one();
            std::future::pending::<()>().await;
        }
    }

    async fn retained_inner_future_preserves_context(return_early: bool) {
        let retained = Arc::new(Mutex::new(None));
        let inner_entered = Arc::new(tokio::sync::Notify::new());
        let layer_ready = Arc::new(tokio::sync::Notify::new());
        let layer = {
            let retained = retained.clone();
            let inner_entered = inner_entered.clone();
            let layer_ready = layer_ready.clone();
            tower::layer::layer_fn(move |mut inner: FlowCtrlService| {
                let retained = retained.clone();
                let inner_entered = inner_entered.clone();
                let layer_ready = layer_ready.clone();
                tower::service_fn(move |request: hyper::Request<ReqBody>| {
                    let mut future = inner.call(request);
                    let retained = retained.clone();
                    let inner_entered = inner_entered.clone();
                    let layer_ready = layer_ready.clone();
                    async move {
                        std::future::poll_fn(|cx| {
                            assert!(future.as_mut().poll(cx).is_pending());
                            Poll::Ready(())
                        })
                        .await;
                        *retained.lock().unwrap() = Some(future);
                        inner_entered.notified().await;
                        layer_ready.notify_one();
                        if return_early {
                            Ok::<_, io::Error>(hyper::Response::new(ResBody::from(
                                "early response",
                            )))
                        } else {
                            std::future::pending().await
                        }
                    }
                })
            })
            .compat()
        };
        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![Arc::new(MarkAndWait(inner_entered))]);
        ctrl.conn().graceful_shutdown();
        {
            let handle = layer.handle(&mut req, &mut depot, &mut res, &mut ctrl);
            tokio::pin!(handle);
            if return_early {
                tokio::time::timeout(std::time::Duration::from_secs(2), &mut handle)
                    .await
                    .unwrap();
            } else {
                tokio::select! {
                    _ = &mut handle => panic!("layer should remain pending"),
                    _ = layer_ready.notified() => {},
                }
            }
        }
        assert_eq!(req.uri().path(), "/entered");
        assert_eq!(depot.get::<bool>("inner").ok().copied(), Some(true));
        assert!(ctrl.conn().is_graceful_shutdown());
        let future = retained.lock().unwrap().take().unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), future)
                .await
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn tower_early_response_cancels_retained_inner_future() {
        retained_inner_future_preserves_context(true).await;
    }

    #[tokio::test]
    async fn tower_cancellation_cancels_retained_inner_future() {
        retained_inner_future_preserves_context(false).await;
    }

    #[tokio::test]
    async fn tower_inner_flow_cannot_be_replayed() {
        let layer = tower::layer::layer_fn(|mut inner: FlowCtrlService| {
            tower::service_fn(move |request: hyper::Request<ReqBody>| {
                let mut replay = hyper::Request::new(ReqBody::None);
                *replay.extensions_mut() = request.extensions().clone();
                let response = inner.call(request);
                async move {
                    let response = response.await?;
                    assert!(
                        FlowCtrlService.call(replay).await.is_err(),
                        "completed flow must not be replayed"
                    );
                    Ok::<_, io::Error>(response)
                }
            })
        });
        #[handler]
        async fn goal() -> &'static str {
            "original"
        }
        let router = Router::new().hoop(layer.compat()).get(goal);
        let mut response = TestClient::get("http://localhost/").send(router).await;
        assert_eq!(response.take_string().await.unwrap(), "original");
    }

    #[tokio::test]
    async fn tower_dropped_inner_future_does_not_start_downstream() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        #[derive(Debug)]
        struct RecordCall(Arc<std::sync::atomic::AtomicBool>);
        #[async_trait]
        impl Handler for RecordCall {
            async fn handle(
                &self,
                _: &mut Request,
                _: &mut Depot,
                _: &mut Response,
                _: &mut FlowCtrl,
            ) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let layer = tower::layer::layer_fn(|mut inner: FlowCtrlService| {
            tower::service_fn(move |request: hyper::Request<ReqBody>| {
                let mut future = inner.call(request);
                async move {
                    std::future::poll_fn(|cx| {
                        assert!(future.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    drop(future);
                    tokio::task::yield_now().await;
                    Ok::<_, io::Error>(hyper::Response::new(ResBody::from("fallback")))
                }
            })
        });
        let router = Router::new()
            .hoop(layer.compat())
            .get(RecordCall(called.clone()));
        let mut response = TestClient::get("http://localhost/").send(router).await;
        assert_eq!(response.take_string().await.unwrap(), "fallback");
        assert!(!called.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn tower_dropped_running_inner_future_cancels_downstream() {
        #[derive(Debug)]
        struct NotifyOnDrop(Arc<tokio::sync::Notify>);
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        #[derive(Debug)]
        struct WaitForCancellation {
            entered: Arc<tokio::sync::Notify>,
            cancelled: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl Handler for WaitForCancellation {
            async fn handle(
                &self,
                _: &mut Request,
                _: &mut Depot,
                _: &mut Response,
                _: &mut FlowCtrl,
            ) {
                let _guard = NotifyOnDrop(self.cancelled.clone());
                self.entered.notify_one();
                std::future::pending::<()>().await;
            }
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(tokio::sync::Notify::new());
        let layer = {
            let entered = entered.clone();
            let cancelled = cancelled.clone();
            tower::layer::layer_fn(move |mut inner: FlowCtrlService| {
                let entered = entered.clone();
                let cancelled = cancelled.clone();
                tower::service_fn(move |request: hyper::Request<ReqBody>| {
                    let mut future = inner.call(request);
                    let entered = entered.clone();
                    let cancelled = cancelled.clone();
                    async move {
                        std::future::poll_fn(|cx| {
                            assert!(future.as_mut().poll(cx).is_pending());
                            Poll::Ready(())
                        })
                        .await;
                        entered.notified().await;
                        drop(future);
                        cancelled.notified().await;
                        Ok::<_, io::Error>(hyper::Response::new(ResBody::from("fallback")))
                    }
                })
            })
        };
        let router = Router::new()
            .hoop(layer.compat())
            .get(WaitForCancellation { entered, cancelled });
        let mut response = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            TestClient::get("http://localhost/").send(router),
        )
        .await
        .unwrap();
        assert_eq!(response.take_string().await.unwrap(), "fallback");
    }

    #[derive(Debug)]
    struct RejectBody;

    impl TryFrom<ReqBody> for RejectBody {
        type Error = io::Error;
        fn try_from(_: ReqBody) -> Result<Self, Self::Error> {
            Err(io::Error::other("body conversion failed"))
        }
    }

    impl Body for RejectBody {
        type Data = Bytes;
        type Error = io::Error;
        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(None)
        }
    }

    #[tokio::test]
    async fn tower_body_conversion_error_preserves_request_metadata() {
        let layer = tower::layer::layer_fn(|_| {
            tower::service_fn(|_: hyper::Request<RejectBody>| {
                ready(Ok::<_, io::Error>(hyper::Response::new(ResBody::None)))
            })
        })
        .compat::<RejectBody>();
        let mut req = Request::new();
        req.set_uri("/original".parse().unwrap());
        req.add_header("x-original", "present", true).unwrap();
        req.extensions_mut().insert(42_u32);
        let mut res = Response::new();
        layer
            .handle(
                &mut req,
                &mut Depot::new(),
                &mut res,
                &mut FlowCtrl::new(vec![]),
            )
            .await;
        assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
        assert_eq!(req.uri().path(), "/original");
        assert_eq!(
            req.header::<String>("x-original").as_deref(),
            Some("present")
        );
        assert_eq!(req.extensions().get::<u32>(), Some(&42));
    }

    #[tokio::test]
    async fn test_tower_layer() {
        struct TestService<S> {
            inner: S,
        }

        impl<S, Req> tower::Service<Req> for TestService<S>
        where
            S: Service<Req>,
        {
            type Response = S::Response;
            type Error = S::Error;
            type Future = S::Future;

            fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                self.inner.poll_ready(cx)
            }

            fn call(&mut self, req: Req) -> Self::Future {
                self.inner.call(req)
            }
        }

        struct MyServiceLayer;

        impl<S> Layer<S> for MyServiceLayer {
            type Service = TestService<S>;

            fn layer(&self, inner: S) -> Self::Service {
                TestService { inner }
            }
        }

        #[handler]
        async fn hello() -> &'static str {
            "Hello World"
        }
        let router = Router::new().hoop(MyServiceLayer.compat()).get(hello);
        assert_eq!(
            TestClient::get("http://127.0.0.1:8698")
                .send(router)
                .await
                .take_string()
                .await
                .unwrap(),
            "Hello World"
        );
    }

    #[derive(Clone)]
    struct NotReadyService;

    impl Service<hyper::Request<ReqBody>> for NotReadyService {
        type Response = hyper::Response<Full<Bytes>>;
        type Error = io::Error;
        type Future = Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Err(io::Error::other("not ready")))
        }

        fn call(&mut self, _req: hyper::Request<ReqBody>) -> Self::Future {
            ready(Ok(hyper::Response::new(Full::new(Bytes::from_static(
                b"unused",
            )))))
        }
    }

    #[derive(Clone)]
    struct FailingService;

    impl Service<hyper::Request<ReqBody>> for FailingService {
        type Response = hyper::Response<Full<Bytes>>;
        type Error = io::Error;
        type Future = Ready<Result<Self::Response, io::Error>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: hyper::Request<ReqBody>) -> Self::Future {
            ready(Err(io::Error::other("boom")))
        }
    }

    #[tokio::test]
    async fn test_tower_service_compat_ready_error_renders_consistent_message() {
        let mut response = TestClient::get("http://127.0.0.1:8698")
            .send(NotReadyService.compat())
            .await;

        assert_eq!(
            response.status_code,
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        let ResBody::Error(error) = response.take_body() else {
            panic!("expected an error response body");
        };
        assert_eq!(error.code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            error.cause.as_ref().map(ToString::to_string).as_deref(),
            Some("tower service not ready")
        );
    }

    #[tokio::test]
    async fn test_tower_service_compat_call_error_renders_consistent_message() {
        let mut response = TestClient::get("http://127.0.0.1:8698")
            .send(FailingService.compat())
            .await;

        assert_eq!(
            response.status_code,
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        let ResBody::Error(error) = response.take_body() else {
            panic!("expected an error response body");
        };
        assert_eq!(error.code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            error.cause.as_ref().map(ToString::to_string).as_deref(),
            Some("call tower service failed: boom")
        );
    }

    #[tokio::test]
    async fn sharded_tower_layer_recovers_after_transient_poll_ready_failure() {
        use std::sync::atomic::AtomicBool;

        #[derive(Clone)]
        struct FlakyReadyLayer {
            fail_next: Arc<AtomicBool>,
        }

        struct FlakyReadyService<S> {
            inner: S,
            fail_next: Arc<AtomicBool>,
        }

        impl<S> Layer<S> for FlakyReadyLayer {
            type Service = FlakyReadyService<S>;

            fn layer(&self, inner: S) -> Self::Service {
                FlakyReadyService {
                    inner,
                    fail_next: self.fail_next.clone(),
                }
            }
        }

        impl<S, Req> Service<Req> for FlakyReadyService<S>
        where
            S: Service<Req, Error = io::Error>,
        {
            type Response = S::Response;
            type Error = io::Error;
            type Future = S::Future;

            fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Poll::Ready(Err(io::Error::other("transient poll_ready failure")));
                }
                self.inner.poll_ready(cx)
            }

            fn call(&mut self, req: Req) -> Self::Future {
                self.inner.call(req)
            }
        }

        #[handler]
        async fn ok_handler() -> &'static str {
            "recovered"
        }

        let fail_next = Arc::new(AtomicBool::new(true));
        let layer = FlakyReadyLayer {
            fail_next: fail_next.clone(),
        }
        .compat_sharded::<ReqBody>(2, 0);
        let service = salvo_core::Service::new(Router::new().hoop(layer).get(ok_handler));

        // First call triggers the transient `poll_ready` error on shard 0.
        let first = TestClient::get("http://127.0.0.1:8698")
            .send(&service)
            .await;
        assert_eq!(first.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));

        // Subsequent calls across all shards (including shard 0) succeed via self-healing.
        for _ in 0..4 {
            let mut next = TestClient::get("http://127.0.0.1:8698")
                .send(&service)
                .await;
            assert_eq!(next.status_code, Some(StatusCode::OK));
            assert_eq!(next.take_string().await.unwrap(), "recovered");
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct CustomExt(&'static str);

    #[tokio::test]
    async fn tower_layer_short_circuit_preserves_request_extensions_for_outer_hoop() {
        let outer_verified = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let outer_verified_flag = outer_verified.clone();

        #[derive(Clone)]
        struct OuterHoop(Arc<std::sync::atomic::AtomicBool>);

        #[async_trait]
        impl Handler for OuterHoop {
            async fn handle(
                &self,
                req: &mut Request,
                depot: &mut Depot,
                res: &mut Response,
                ctrl: &mut FlowCtrl,
            ) {
                req.extensions_mut().insert(CustomExt("outer-auth"));
                ctrl.call_next(req, depot, res).await;
                assert_eq!(
                    req.extensions().get::<CustomExt>(),
                    Some(&CustomExt("outer-auth"))
                );
                self.0.store(true, Ordering::SeqCst);
            }
        }

        #[handler]
        async fn unreachable_goal() {
            panic!("short-circuiting tower layer must not invoke inner goal");
        }

        let unauthorized_layer = tower::layer::layer_fn(|_inner: FlowCtrlService| {
            tower::service_fn(|req: hyper::Request<ReqBody>| {
                assert_eq!(
                    req.extensions().get::<CustomExt>(),
                    Some(&CustomExt("outer-auth"))
                );
                let mut response = hyper::Response::new(ResBody::from("unauthorized by tower"));
                *response.status_mut() = StatusCode::UNAUTHORIZED;
                ready(Ok::<_, io::Error>(response))
            })
        })
        .compat();

        let router = Router::with_path("protected")
            .hoop(OuterHoop(outer_verified_flag))
            .hoop(unauthorized_layer)
            .get(unreachable_goal);

        let mut response = TestClient::get("http://localhost/protected")
            .send(router)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::UNAUTHORIZED));
        assert_eq!(
            response.take_string().await.unwrap(),
            "unauthorized by tower"
        );
        assert!(outer_verified.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn tower_layer_call_error_preserves_request_extensions_for_outer_hoop_and_catcher() {
        #[handler]
        async fn outer_hoop(
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            req.extensions_mut().insert(CustomExt("trace-context"));
            ctrl.call_next(req, depot, res).await;
            assert_eq!(
                req.extensions().get::<CustomExt>(),
                Some(&CustomExt("trace-context"))
            );
        }

        #[handler]
        async fn catch_error(req: &mut Request, res: &mut Response, ctrl: &mut FlowCtrl) {
            assert_eq!(
                req.extensions().get::<CustomExt>(),
                Some(&CustomExt("trace-context"))
            );
            res.render("caught error with extension");
            ctrl.skip_rest();
        }

        #[handler]
        async fn unreachable_goal() {
            panic!("failing tower layer must not invoke inner goal");
        }

        let failing_layer = tower::layer::layer_fn(|_inner: FlowCtrlService| {
            tower::service_fn(|req: hyper::Request<ReqBody>| {
                assert_eq!(
                    req.extensions().get::<CustomExt>(),
                    Some(&CustomExt("trace-context"))
                );
                ready(Err::<hyper::Response<ResBody>, _>(io::Error::other(
                    "layer error",
                )))
            })
        })
        .compat();

        let router = Router::with_path("fail")
            .hoop(outer_hoop)
            .hoop(failing_layer)
            .get(unreachable_goal);
        let service = salvo_core::Service::new(router)
            .catcher(salvo_core::catcher::Catcher::default().hoop(catch_error));

        let mut response = TestClient::get("http://localhost/fail")
            .send(&service)
            .await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(
            response.take_string().await.unwrap(),
            "caught error with extension"
        );
    }

    #[tokio::test]
    async fn tower_layer_cancellation_before_inner_call_restores_request_extensions() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let layer = {
            let entered = entered.clone();
            tower::layer::layer_fn(move |_inner: FlowCtrlService| {
                let entered = entered.clone();
                tower::service_fn(move |request: hyper::Request<ReqBody>| {
                    assert_eq!(
                        request.extensions().get::<CustomExt>(),
                        Some(&CustomExt("cancel-safe"))
                    );
                    entered.notify_one();
                    std::future::pending::<Result<hyper::Response<ResBody>, io::Error>>()
                })
            })
            .compat()
        };

        let mut req = Request::new();
        req.extensions_mut().insert(CustomExt("cancel-safe"));
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![]);
        {
            let handle = layer.handle(&mut req, &mut depot, &mut res, &mut ctrl);
            tokio::pin!(handle);
            tokio::select! {
                _ = &mut handle => panic!("pending tower layer must not complete"),
                _ = entered.notified() => {},
            }
        }
        assert_eq!(
            req.extensions().get::<CustomExt>(),
            Some(&CustomExt("cancel-safe"))
        );
    }
}
