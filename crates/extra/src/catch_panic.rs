//! Middleware that catches panics in handlers.
//!
//! This middleware catches panics and writes a `500 Internal Server Error` response.
//! It should be installed as the outermost middleware.
//!
//! # Example
//!
//! ```no_run
//! use salvo_core::prelude::*;
//! use salvo_extra::catch_panic::CatchPanic;
//!
//! #[handler]
//! async fn hello() {
//!     panic!("panic error!");
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let router = Router::new().hoop(CatchPanic::new()).get(hello);
//!     let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
//!     Server::new(acceptor).serve(router).await;
//! }
//! ```

use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;

use salvo_core::http::header::{LOCATION, SET_COOKIE};
use salvo_core::http::{Request, Response, StatusError};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

/// Middleware that catches panics in handlers and converts them to HTTP 500 responses.
///
/// This middleware should be registered as the first middleware in your router chain
/// to ensure it catches panics from all subsequent handlers and middlewares.
///
/// View [module level documentation](index.html) for more details.
#[derive(Default, Debug)]
pub struct CatchPanic {}
impl CatchPanic {
    /// Creates a new `CatchPanic` middleware.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {}
    }
}

#[async_trait]
impl Handler for CatchPanic {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        if let Err(e) = AssertUnwindSafe(ctrl.call_next(req, depot, res))
            .catch_unwind()
            .await
        {
            // Log the panic payload, but do not attach it to the response cause:
            // if the app renders `StatusError::cause`, that would leak internal
            // details (and possibly request data) to clients.
            tracing::error!(error = ?e, "panic occurred");
            let version = res.version();
            let mut headers = std::mem::take(res.headers_mut());
            headers.remove(SET_COOKIE);
            headers.remove(LOCATION);
            let extensions = std::mem::take(&mut res.extensions);
            *res = Response::new();
            *res.version_mut() = version;
            res.set_headers(headers);
            res.extensions = extensions;
            res.render(StatusError::internal_server_error().brief("panic occurred on server"));
            if ctrl.is_catching() {
                salvo_core::catcher::write_error_default(req, res, None);
            }
            // Outer middleware must not commit partially updated state.
            ctrl.cease();
        }
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};
    use tracing_test::traced_test;

    use super::*;

    #[tokio::test]
    async fn interruption_ceases_the_flow_for_outer_middleware() {
        #[handler]
        async fn interrupted() {
            panic!("interrupted");
        }
        let mut ctrl = FlowCtrl::new(vec![std::sync::Arc::new(interrupted)]);
        CatchPanic::new()
            .handle(
                &mut Request::default(),
                &mut Depot::new(),
                &mut Response::new(),
                &mut ctrl,
            )
            .await;
        assert!(ctrl.is_ceased());
    }

    #[tokio::test]
    async fn replacement_error_discards_previous_encoding_and_length() {
        #[handler]
        async fn panicking(res: &mut Response) {
            res.add_header("content-encoding", "gzip", true).unwrap();
            res.add_header("content-length", "1", true).unwrap();
            res.add_header("etag", "old", true).unwrap();
            res.render("x");
            panic!("test panic after preparing response");
        }
        let service = Service::new(Router::new().hoop(CatchPanic::new()).get(panicking));
        let mut response = TestClient::get("http://localhost/").send(&service).await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert!(response.headers().get("content-encoding").is_none());
        assert!(response.headers().get("content-length").is_none());
        assert!(response.headers().get("etag").is_none());
        assert!(
            response
                .take_string()
                .await
                .unwrap()
                .contains("panic occurred")
        );
    }

    #[tokio::test]
    async fn panic_discards_uncommitted_cookies_location_and_skips_remaining_catcher_hoops() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use salvo_core::catcher::Catcher;

        #[handler]
        async fn panicking_login(res: &mut Response) {
            res.add_header("x-trace-id", "keep-me", true).unwrap();
            res.add_header("set-cookie", "raw=uncommitted", false)
                .unwrap();
            res.add_header("location", "/dashboard", true).unwrap();
            panic!("aborted after staging session cookie");
        }

        let service = Service::new(Router::new().hoop(CatchPanic::new()).get(panicking_login));
        let response = service
            .handle(TestClient::get("http://localhost/").build())
            .await
            .into_hyper();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response.headers()["x-trace-id"], "keep-me");
        assert!(response.headers().get("set-cookie").is_none());
        assert!(response.headers().get("location").is_none());

        let trailing = Arc::new(AtomicUsize::new(0));
        struct TrailingCatcher(Arc<AtomicUsize>);
        #[async_trait]
        impl Handler for TrailingCatcher {
            async fn handle(
                &self,
                _req: &mut Request,
                _depot: &mut Depot,
                _res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        #[handler]
        async fn panic_in_catcher() {
            panic!("catcher panic");
        }

        let service = Service::new(Router::new()).catcher(
            Catcher::default()
                .hoop(CatchPanic::new())
                .hoop(panic_in_catcher)
                .hoop(TrailingCatcher(trailing.clone())),
        );
        let mut res = TestClient::get("http://localhost/missing")
            .add_header("accept", "text/plain", true)
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(res.headers().get("content-type").is_some());
        let body = res.take_string().await.unwrap();
        assert!(body.contains("500"));
        assert!(body.contains("panic occurred on server"));
        assert_eq!(trailing.load(Ordering::SeqCst), 0);

        let hyper_res = service
            .handle(
                TestClient::get("http://localhost/missing")
                    .add_header("accept", "text/plain", true)
                    .build(),
            )
            .await
            .into_hyper();
        assert_eq!(hyper_res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let wire_bytes = http_body_util::BodyExt::collect(hyper_res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let wire_text = std::str::from_utf8(&wire_bytes).unwrap();
        assert!(wire_text.contains("panic occurred on server"));
        assert_eq!(trailing.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[traced_test]
    async fn test_catch_panic() {
        #[handler]
        async fn hello() -> &'static str {
            panic!("panic error!");
        }

        let router = Router::new()
            .hoop(CatchPanic::new())
            .push(Router::with_path("hello").get(hello));

        TestClient::get("http://127.0.0.1:5801/hello")
            .send(router)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(logs_contain("panic occurred"));
    }
}
