//! Cache hits and coalesced followers must preserve the inner handler's header decisions.
#![allow(missing_docs, clippy::unwrap_used)]

use std::borrow::Borrow;
use std::convert::Infallible;
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "moka-store")]
use salvo_cache::MokaStore;
use salvo_cache::{Cache, CacheStore, CachedEntry};
use salvo_core::prelude::*;
use salvo_core::test::TestClient;
use tokio::sync::{Notify, Semaphore};

#[handler]
async fn outer(req: &mut Request, res: &mut Response) {
    for (input, output) in [("x-outer-label", "x-label"), ("x-outer-id", "x-request-id")] {
        for value in req.headers().get_all(input) {
            res.headers_mut().append(output, value.clone());
        }
    }
}

#[cfg(feature = "moka-store")]
#[derive(Debug)]
struct Page {
    calls: Arc<AtomicUsize>,
    remove: bool,
}

#[cfg(feature = "moka-store")]
#[async_trait]
impl Handler for Page {
    async fn handle(&self, _: &mut Request, _: &mut Depot, res: &mut Response, _: &mut FlowCtrl) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.remove {
            res.headers_mut().remove("x-label");
        } else {
            res.add_header("x-label", "fixed", true).unwrap();
        }
        res.render("body");
    }
}

fn key(_: &mut Request, _: &Depot) -> Option<String> {
    Some("one-key".into())
}

#[cfg(feature = "moka-store")]
#[tokio::test]
async fn deferred_request_ids_are_fresh_on_cache_hits() {
    use salvo_extra::request_id::RequestId;

    let calls = Arc::new(AtomicUsize::new(0));
    let service = Service::new(
        Router::new()
            .hoop(
                RequestId::new()
                    .overwrite(false)
                    .defer_response_header(true),
            )
            .hoop(Cache::new(MokaStore::new(10), key))
            .get(Page {
                calls: calls.clone(),
                remove: false,
            }),
    );
    for id in ["first", "second"] {
        let response = TestClient::get("http://localhost/")
            .add_header("x-request-id", id, true)
            .send(&service)
            .await;
        assert_eq!(response.headers()["x-request-id"], id);
        assert_eq!(response.headers()["x-label"], "fixed");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn appended_headers_require_the_same_ordered_outer_values() {
    #[handler]
    async fn append(res: &mut Response) {
        res.add_header("x-label", "inner", false).unwrap();
        res.render("body");
    }

    let store = Store::default();
    let service = Service::new(
        Router::new()
            .hoop(outer)
            .hoop(Cache::new(store.clone(), key))
            .get(append),
    );
    for labels in [
        &["one"][..],
        &["two"],
        &["two", "two"],
        &["two", "one"],
        &["one", "two"],
        &["one", "two"],
        &[],
        &["new"],
    ] {
        let mut request = TestClient::get("http://localhost/");
        for &label in labels {
            request = request.add_header("x-outer-label", label, false);
        }
        let response = request.send(&service).await;
        let values: Vec<_> = response
            .headers()
            .get_all("x-label")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(values, [labels, &["inner"]].concat());
    }
    // Only the consecutive identical contexts can share an entry.
    assert_eq!(store.0.saves.load(Ordering::SeqCst), 7);
}

#[cfg(feature = "moka-store")]
#[tokio::test]
async fn same_value_rewrites_and_fresh_request_ids_match_uncached_responses() {
    let calls = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .hoop(outer)
        .hoop(Cache::new(MokaStore::new(10), key))
        .goal(Page {
            calls: calls.clone(),
            remove: false,
        });
    let service = Service::new(router);
    for (label, id, expected_calls) in [
        ("fixed", "one", 1),
        ("changed", "two", 2),
        ("changed", "two", 2),
    ] {
        let response = TestClient::get("http://localhost/")
            .add_header("x-outer-label", label, true)
            .add_header("x-outer-id", id, true)
            .send(&service)
            .await;
        assert_eq!(response.headers()["x-label"], "fixed");
        assert_eq!(response.headers()["x-request-id"], id);
        assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
    }
}

#[cfg(feature = "moka-store")]
#[tokio::test]
async fn newly_added_outer_header_cannot_bypass_an_inner_deletion() {
    let calls = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .hoop(outer)
        .hoop(Cache::new(MokaStore::new(10), key))
        .goal(Page {
            calls: calls.clone(),
            remove: true,
        });
    let service = Service::new(router);
    for label in [None, Some("new"), Some("new")] {
        let mut request = TestClient::get("http://localhost/");
        if let Some(label) = label {
            request = request.add_header("x-outer-label", label, true);
        }
        let response = request.send(&service).await;
        assert!(!response.headers().contains_key("x-label"));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[derive(Debug, Default)]
struct StoreInner {
    entry: Mutex<Option<CachedEntry>>,
    loads: AtomicUsize,
    saves: AtomicUsize,
    follower_loaded: Notify,
}

#[derive(Clone, Debug, Default)]
struct Store(Arc<StoreInner>);

impl CacheStore for Store {
    type Error = Infallible;
    type Key = String;
    async fn load_entry<Q>(&self, _: &Q) -> Option<CachedEntry>
    where
        String: Borrow<Q>,
        Q: Hash + Eq + Sync,
    {
        if self.0.loads.fetch_add(1, Ordering::SeqCst) == 1 {
            self.0.follower_loaded.notify_one();
        }
        self.0.entry.lock().unwrap().clone()
    }
    async fn save_entry(&self, _: String, entry: CachedEntry) -> Result<(), Infallible> {
        self.0.saves.fetch_add(1, Ordering::SeqCst);
        *self.0.entry.lock().unwrap() = Some(entry);
        Ok(())
    }
}

#[derive(Debug)]
struct GatedPage {
    calls: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    gate: Arc<Semaphore>,
    overwrite: bool,
}
#[async_trait]
impl Handler for GatedPage {
    async fn handle(&self, _: &mut Request, _: &mut Depot, res: &mut Response, _: &mut FlowCtrl) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.gate.acquire().await.unwrap().forget();
        res.add_header("x-label", "fixed", self.overwrite).unwrap();
        res.render("body");
    }
}

#[tokio::test]
async fn coalesced_follower_validates_its_own_outer_context() {
    check_follower(true).await;
    check_follower(false).await;
}

async fn check_follower(overwrite: bool) {
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Semaphore::new(0));
    let store = Store::default();
    let router = Arc::new(
        Router::new()
            .hoop(outer)
            .hoop(Cache::new(store.clone(), key))
            .goal(GatedPage {
                calls: calls.clone(),
                entered: entered.clone(),
                gate: gate.clone(),
                overwrite,
            }),
    );
    let leader_router = router.clone();
    let leader = tokio::spawn(async move {
        TestClient::get("http://localhost/")
            .add_header("x-outer-label", "fixed", true)
            .send(leader_router)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    let follower = tokio::spawn(async move {
        TestClient::get("http://localhost/")
            .add_header("x-outer-label", "changed", true)
            .send(router)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), store.0.follower_loaded.notified())
        .await
        .unwrap();
    gate.add_permits(1);
    assert_eq!(leader.await.unwrap().headers()["x-label"], "fixed");
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("a follower with a different header context must run the handler");
    gate.add_permits(1);
    let response = follower.await.unwrap();
    let values: Vec<_> = response
        .headers()
        .get_all("x-label")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    if overwrite {
        assert_eq!(values, ["fixed"]);
    } else {
        assert_eq!(values, ["changed", "fixed"]);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn ceased_responses_are_neither_stored_nor_shared_with_followers() {
    #[handler]
    async fn stop(req: &mut Request, res: &mut Response, ctrl: &mut FlowCtrl) {
        tokio::task::yield_now().await;
        res.add_header("x-origin", req.headers()["x-input"].clone(), true)
            .unwrap();
        res.render("ok");
        if req.headers().contains_key("x-cease") {
            ctrl.cease();
        } else {
            ctrl.skip_rest();
        }
    }

    let store = Store::default();
    let service = Service::new(Router::new().hoop(Cache::new(store.clone(), key)).get(stop));
    let request = |label: &'static str| {
        TestClient::get("http://localhost/").add_header("x-input", label, true)
    };
    let leader = request("leader")
        .add_header("x-cease", "1", true)
        .send(&service);
    let follower = request("follower")
        .add_header("x-cease", "1", true)
        .send(&service);
    tokio::pin!(leader, follower);
    // Poll up to the handler's yield, then park the follower on the same key.
    assert!(futures_util::poll!(&mut leader).is_pending());
    assert!(futures_util::poll!(&mut follower).is_pending());
    let first = leader.await;
    let second = tokio::time::timeout(Duration::from_secs(3), follower)
        .await
        .unwrap();
    assert_eq!(first.headers()["x-origin"], "leader");
    assert_eq!(second.headers()["x-origin"], "follower");
    assert_eq!(store.0.saves.load(Ordering::SeqCst), 0);

    // skip_rest() still allows outer middleware to finish its work.
    let _ = request("cacheable").send(&service).await;
    let hit = request("hit").send(&service).await;
    assert_eq!(hit.headers()["x-origin"], "cacheable");
    assert_eq!(store.0.saves.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelled_leader_is_replaced_by_a_single_follower() {
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Semaphore::new(0));
    let page = GatedPage {
        calls: calls.clone(),
        gate: gate.clone(),
        entered: Arc::new(Notify::new()),
        overwrite: true,
    };
    let store = Store::default();
    let service = Service::new(Router::new().hoop(Cache::new(store.clone(), key)).get(page));
    let request = || Box::pin(TestClient::get("http://localhost/").send(&service));
    let mut leader = request();
    let mut first = request();
    let mut second = request();
    assert!(futures_util::poll!(&mut leader).is_pending());
    assert!(futures_util::poll!(&mut first).is_pending());
    assert!(futures_util::poll!(&mut second).is_pending());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(leader);
    assert!(futures_util::poll!(&mut first).is_pending());
    assert!(futures_util::poll!(&mut second).is_pending());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    gate.add_permits(1);
    let (a, b) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(first, second)
    })
    .await
    .unwrap();
    assert_eq!(a.headers()["x-label"], "fixed");
    assert_eq!(b.headers()["x-label"], "fixed");
    assert_eq!(store.0.saves.load(Ordering::SeqCst), 1);
}
