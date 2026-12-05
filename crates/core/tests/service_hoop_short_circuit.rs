//! Verify that service-level middleware short-circuits downstream hoops when
//! stamping an error or redirect on 400, 404, and 405 requests, while around
//! middleware still observes the pre-populated fallback status code.
#![cfg(feature = "test")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use salvo_core::catcher::Catcher;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};

#[handler]
async fn item_goal() -> &'static str {
    "item"
}

#[tokio::test]
async fn service_middleware_stamping_stops_later_hoops_on_unmatched_and_invalid_paths() {
    for (url, expected_fallback) in [
        ("http://localhost/missing", StatusCode::NOT_FOUND),
        ("http://localhost/items", StatusCode::METHOD_NOT_ALLOWED),
        ("http://localhost/%00/items", StatusCode::BAD_REQUEST),
    ] {
        let observed_before = Arc::new(Mutex::new(None));
        let observed_after = Arc::new(Mutex::new(None));
        let trailing_calls = Arc::new(AtomicUsize::new(0));

        struct ObserverHoop {
            before: Arc<Mutex<Option<StatusCode>>>,
            after: Arc<Mutex<Option<StatusCode>>>,
        }
        #[async_trait]
        impl Handler for ObserverHoop {
            async fn handle(
                &self,
                req: &mut Request,
                depot: &mut Depot,
                res: &mut Response,
                ctrl: &mut FlowCtrl,
            ) {
                *self.before.lock().unwrap() = res.status_code;
                ctrl.call_next(req, depot, res).await;
                *self.after.lock().unwrap() = res.status_code;
            }
        }

        #[handler]
        async fn auth_reject(res: &mut Response) {
            // Rely on automatic terminal-response short-circuiting without calling `skip_rest()`.
            res.render(StatusError::unauthorized());
        }

        struct TrailingHoop(Arc<AtomicUsize>);
        #[async_trait]
        impl Handler for TrailingHoop {
            async fn handle(
                &self,
                _req: &mut Request,
                _depot: &mut Depot,
                res: &mut Response,
                _ctrl: &mut FlowCtrl,
            ) {
                self.0.fetch_add(1, Ordering::SeqCst);
                res.status_code(StatusCode::IM_A_TEAPOT);
            }
        }

        use std::sync::Mutex;
        let service = Service::new(Router::with_path("items").get(item_goal))
            .hoop(ObserverHoop {
                before: observed_before.clone(),
                after: observed_after.clone(),
            })
            .hoop(auth_reject)
            .hoop(TrailingHoop(trailing_calls.clone()));

        let response = TestClient::delete(url).send(&service).await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::UNAUTHORIZED),
            "{url}"
        );
        assert_eq!(
            *observed_before.lock().unwrap(),
            Some(expected_fallback),
            "{url}"
        );
        assert_eq!(
            *observed_after.lock().unwrap(),
            Some(StatusCode::UNAUTHORIZED),
            "{url}"
        );
        assert_eq!(trailing_calls.load(Ordering::SeqCst), 0, "{url}");
    }
}

#[tokio::test]
async fn clearing_status_in_service_hoop_on_invalid_path_retains_400_bad_request() {
    #[handler]
    async fn clear_status(res: &mut Response) {
        res.status_code = None;
    }

    let service = Service::new(Router::with_path("items").get(item_goal)).hoop(clear_status);
    let mut response = TestClient::get("http://localhost/%00/items")
        .send(&service)
        .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    assert!(
        response
            .take_string()
            .await
            .unwrap()
            .contains("Bad Request")
    );
}

#[tokio::test]
async fn catcher_hoops_continue_chaining_until_skip_rest() {
    let seen = Arc::new(AtomicUsize::new(0));

    struct InspectError(Arc<AtomicUsize>);
    #[async_trait]
    impl Handler for InspectError {
        async fn handle(
            &self,
            _req: &mut Request,
            _depot: &mut Depot,
            res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            assert_eq!(res.status_code, Some(StatusCode::NOT_FOUND));
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[handler]
    async fn render_404(res: &mut Response, ctrl: &mut FlowCtrl) {
        res.render("custom 404");
        ctrl.skip_rest();
    }

    let service = Service::new(Router::new()).catcher(
        Catcher::default()
            .hoop(InspectError(seen.clone()))
            .hoop(render_404),
    );
    let mut response = TestClient::get("http://localhost/missing")
        .send(&service)
        .await;
    assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND));
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    assert_eq!(response.take_string().await.unwrap(), "custom 404");
}
