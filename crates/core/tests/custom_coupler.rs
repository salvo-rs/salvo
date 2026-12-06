//! External crates can name `HyperHandler` and implement custom `Coupler` + Hyper service wrappers.

#![cfg(all(feature = "server", feature = "server-handle", feature = "http1"))]

use std::io::{Error as IoError, Result as IoResult};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt};
use hyper::service::Service as HyperService;
use salvo_core::HyperHandler;
use salvo_core::conn::{Accepted, Acceptor, Coupler, Holding, HttpBuilder, Listener, TcpListener};
use salvo_core::fuse::ArcFusePolicy;
use salvo_core::http::body::{HyperBody, ResBody};
use salvo_core::prelude::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug)]
struct ConnectionRequestSeq(usize);

#[derive(Clone)]
struct ObservingHyperService {
    inner: HyperHandler,
    request_counter: Arc<AtomicUsize>,
    completed_bodies: Arc<AtomicUsize>,
}

impl HyperService<hyper::Request<HyperBody>> for ObservingHyperService {
    type Response = hyper::Response<ResBody>;
    type Error = hyper::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, mut req: hyper::Request<HyperBody>) -> Self::Future {
        let seq = self.request_counter.fetch_add(1, Ordering::Relaxed) + 1;
        req.extensions_mut().insert(ConnectionRequestSeq(seq));
        let fut = self.inner.call(req);
        let completed_bodies = self.completed_bodies.clone();
        Box::pin(async move {
            let mut res = fut.await?;
            let body = std::mem::replace(res.body_mut(), ResBody::None).observe(move |_| {
                completed_bodies.fetch_add(1, Ordering::Relaxed);
            });
            *res.body_mut() = body;
            Ok(res)
        })
    }
}

#[derive(Debug)]
struct ObservingCoupler<S> {
    request_counter: Arc<AtomicUsize>,
    completed_bodies: Arc<AtomicUsize>,
    _marker: std::marker::PhantomData<fn() -> S>,
}

impl<S> Coupler for ObservingCoupler<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    type Stream = S;

    fn couple(
        &self,
        stream: Self::Stream,
        handler: salvo_core::conn::HyperHandler,
        builder: Arc<HttpBuilder>,
        graceful_stop_token: Option<CancellationToken>,
    ) -> BoxFuture<'static, IoResult<()>> {
        assert_eq!(handler.http_scheme(), &http::uri::Scheme::HTTP);
        assert!(handler.local_addr().is_ipv4());
        assert!(handler.remote_addr().is_ipv4());

        let fuse_config = handler.fuse_config();
        let conn_ctrl = handler.conn_ctrl().clone();
        let service = ObservingHyperService {
            inner: handler,
            request_counter: self.request_counter.clone(),
            completed_bodies: self.completed_bodies.clone(),
        };
        async move {
            builder
                .serve_connection(stream, service, fuse_config, conn_ctrl, graceful_stop_token)
                .await
                .map_err(IoError::other)
        }
        .boxed()
    }
}

struct ObservingAcceptor<A> {
    inner: A,
    request_counter: Arc<AtomicUsize>,
    completed_bodies: Arc<AtomicUsize>,
}

impl<A> Acceptor for ObservingAcceptor<A>
where
    A: Acceptor,
    A::Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    type Coupler = ObservingCoupler<A::Stream>;
    type Stream = A::Stream;

    fn holdings(&self) -> &[Holding] {
        self.inner.holdings()
    }

    async fn accept(
        &mut self,
        fuse_policy: Option<ArcFusePolicy>,
    ) -> IoResult<Accepted<Self::Coupler, Self::Stream>> {
        let Accepted {
            stream,
            fuse_config,
            conn_ctrl,
            local_addr,
            remote_addr,
            http_scheme,
            ..
        } = self.inner.accept(fuse_policy).await?;
        Ok(Accepted {
            coupler: ObservingCoupler {
                request_counter: self.request_counter.clone(),
                completed_bodies: self.completed_bodies.clone(),
                _marker: std::marker::PhantomData,
            },
            stream,
            fuse_config,
            conn_ctrl,
            local_addr,
            remote_addr,
            http_scheme,
        })
    }
}

#[handler]
async fn inspect_seq(req: &mut Request) -> String {
    let seq = req
        .extensions()
        .get::<ConnectionRequestSeq>()
        .map(|s| s.0)
        .unwrap_or(0);
    format!("seq={seq}")
}

#[tokio::test]
async fn downstream_can_implement_coupler_with_hyper_handler() {
    let base_acceptor = TcpListener::new("127.0.0.1:0").bind().await;
    let addr = base_acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .unwrap();

    let request_counter = Arc::new(AtomicUsize::new(0));
    let completed_bodies = Arc::new(AtomicUsize::new(0));
    let acceptor = ObservingAcceptor {
        inner: base_acceptor,
        request_counter: request_counter.clone(),
        completed_bodies: completed_bodies.clone(),
    };

    let server = Server::new(acceptor);
    let handle = server.handle();
    let router = Router::new().get(inspect_seq);
    let server_task = tokio::spawn(async move {
        server.serve(router).await;
    });

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut raw))
        .await
        .unwrap()
        .unwrap();

    assert!(
        raw.starts_with("HTTP/1.1 200 OK\r\n"),
        "unexpected response: {raw:?}"
    );
    assert!(
        raw.ends_with("\r\n\r\nseq=1"),
        "unexpected response: {raw:?}"
    );
    assert_eq!(request_counter.load(Ordering::Relaxed), 1);
    assert_eq!(completed_bodies.load(Ordering::Relaxed), 1);

    handle.stop_graceful(Some(Duration::from_secs(1)));
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .unwrap()
        .unwrap();
}
