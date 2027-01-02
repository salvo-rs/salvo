//! Regression tests for private cache isolation, legacy store migration, and
//! fail-closed bypass semantics under `Cache::new_private`.
#![allow(missing_docs, clippy::unwrap_used)]

use std::borrow::Borrow;
use std::collections::HashMap;
use std::convert::Infallible;
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "moka-store")]
use salvo_cache::MokaStore;
use salvo_cache::{Cache, CacheStore, CachedBody, CachedEntry, RequestIssuer};
use salvo_core::http::header::AUTHORIZATION;
use salvo_core::http::{HeaderMap, StatusCode};
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use tokio::sync::Barrier;

#[handler]
async fn whoami_no_private_headers(req: &mut Request, res: &mut Response) {
    let auth = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("anon");
    // Intentionally omits `Set-Cookie` and `Cache-Control: private` to verify
    // isolation does not rely solely on response privacy headers.
    res.render(format!("hello:{auth}"));
}

#[handler]
async fn custom_header_account(req: &mut Request, res: &mut Response) {
    let user = req
        .headers()
        .get("x-account")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("anon");
    res.render(format!("acct:{user}"));
}

/// Simulates an external persistent store (such as Redis or disk) created before
/// `Cache::new_private`, persisting only `(status, headers, body, outer_header_context)`
/// and reconstructing entries via `CachedEntry::new(...).with_outer_header_context(...)`.
#[derive(Clone, Default)]
struct LegacySerializedStore {
    #[allow(clippy::type_complexity)]
    records:
        Arc<Mutex<HashMap<String, (Option<StatusCode>, HeaderMap, CachedBody, Option<HeaderMap>)>>>,
    loads: Arc<AtomicUsize>,
    saves: Arc<AtomicUsize>,
}

impl CacheStore for LegacySerializedStore {
    type Error = Infallible;
    type Key = String;

    async fn load_entry<Q>(&self, key: &Q) -> Option<CachedEntry>
    where
        Self::Key: Borrow<Q>,
        Q: Hash + Eq + Sync,
    {
        self.loads.fetch_add(1, Ordering::SeqCst);
        let (status, headers, body, outer) = self.records.lock().unwrap().get(key)?.clone();
        let entry = CachedEntry::new(status, headers, body);
        Some(match outer {
            Some(ctx) => entry.with_outer_header_context(ctx),
            None => entry,
        })
    }

    async fn save_entry(&self, key: Self::Key, data: CachedEntry) -> Result<(), Self::Error> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        let outer = data.outer_header_context().cloned();
        self.records
            .lock()
            .unwrap()
            .insert(key, (data.status, data.headers, data.body, outer));
        Ok(())
    }
}

#[cfg(feature = "moka-store")]
#[tokio::test]
async fn legacy_authenticated_entry_without_private_headers_never_leaks_to_anon_after_new_private()
{
    let shared_store = MokaStore::new(64);

    // 1. Legacy misconfigured service caches an authenticated user's response that carries
    // neither `Set-Cookie` nor `Cache-Control: private`.
    let legacy_service = Service::new(
        Router::with_path("me")
            .hoop(Cache::new(shared_store.clone(), RequestIssuer::new()).cache_private(true))
            .get(whoami_no_private_headers),
    );
    let mut seeded = TestClient::get("http://localhost/me")
        .add_header("authorization", "fixture-user", true)
        .send(&legacy_service)
        .await;
    assert_eq!(seeded.take_string().await.unwrap(), "hello:fixture-user");

    // 2. Switching to unscoped `Cache::new_private` must completely bypass cache read/write,
    // returning `hello:anon` to anonymous callers instead of `hello:fixture-user`.
    let unscoped_new_private = Service::new(
        Router::with_path("me")
            .hoop(Cache::new_private(
                shared_store.clone(),
                RequestIssuer::new(),
            ))
            .get(whoami_no_private_headers),
    );
    let mut anon = TestClient::get("http://localhost/me")
        .send(&unscoped_new_private)
        .await;
    assert_eq!(anon.take_string().await.unwrap(), "hello:anon");

    let mut other_user = TestClient::get("http://localhost/me")
        .add_header("authorization", "other-user", true)
        .send(&unscoped_new_private)
        .await;
    assert_eq!(other_user.take_string().await.unwrap(), "hello:other-user");

    // 3. Switching the same shared store to public `Cache::new` (`cache_private(false)`)
    // also refuses to replay the pre-existing `private_data` entry to anonymous users.
    let public_migrated = Service::new(
        Router::with_path("me")
            .hoop(Cache::new(shared_store, RequestIssuer::new()))
            .get(whoami_no_private_headers),
    );
    let mut public_anon = TestClient::get("http://localhost/me")
        .send(&public_migrated)
        .await;
    assert_eq!(public_anon.take_string().await.unwrap(), "hello:anon");
}

#[cfg(feature = "moka-store")]
#[tokio::test]
async fn scoped_new_private_namespace_rejects_colliding_legacy_keys_for_anonymous_requests() {
    let shared_store = MokaStore::new(64);

    // Legacy cache keyed purely on raw path `/me` stores an authenticated response
    // lacking `Cache-Control: private` and `Set-Cookie`.
    let legacy_service = Service::new(
        Router::with_path("me")
            .hoop(
                Cache::new(shared_store.clone(), |req: &mut Request, _: &Depot| {
                    Some(req.uri().path().to_owned())
                })
                .cache_private(true),
            )
            .get(whoami_no_private_headers),
    );
    let mut seeded = TestClient::get("http://localhost/me")
        .add_header("authorization", "fixture-user", true)
        .send(&legacy_service)
        .await;
    assert_eq!(seeded.take_string().await.unwrap(), "hello:fixture-user");

    // Migrated service uses `Cache::new_private` with a custom user-scoped issuer whose
    // anonymous key (`"/me"`) collides directly with the legacy un-namespaced key!
    let scoped_new_private = Service::new(
        Router::with_path("me")
            .hoop(Cache::new_private(
                shared_store.clone(),
                |req: &mut Request, _: &Depot| {
                    let path = req.uri().path();
                    match req
                        .headers()
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                    {
                        Some(user) => Some(format!("user:{user}:{path}")),
                        None => Some(path.to_owned()),
                    }
                },
            ))
            .get(whoami_no_private_headers),
    );

    let mut anon_first = TestClient::get("http://localhost/me")
        .send(&scoped_new_private)
        .await;
    assert_eq!(
        anon_first.take_string().await.unwrap(),
        "hello:anon",
        "private-scoped namespace must reject legacy entry even on identical anonymous key"
    );

    // Subsequent anonymous hit now replays the freshly stored `private_scoped` anonymous entry,
    // while authenticated users remain isolated under their own scoped keys.
    let mut anon_second = TestClient::get("http://localhost/me")
        .send(&scoped_new_private)
        .await;
    assert_eq!(anon_second.take_string().await.unwrap(), "hello:anon");

    let mut alice = TestClient::get("http://localhost/me")
        .add_header("authorization", "alice", true)
        .send(&scoped_new_private)
        .await;
    assert_eq!(alice.take_string().await.unwrap(), "hello:alice");
}

#[tokio::test]
async fn legacy_persisted_store_entries_without_private_scope_provenance_are_not_replayed() {
    let persisted = LegacySerializedStore::default();

    let legacy_service = Service::new(
        Router::with_path("me")
            .hoop(
                Cache::new(persisted.clone(), |req: &mut Request, _: &Depot| {
                    Some(req.uri().path().to_owned())
                })
                .cache_private(true),
            )
            .get(whoami_no_private_headers),
    );
    let mut seeded = TestClient::get("http://localhost/me")
        .add_header("authorization", "fixture-user", true)
        .send(&legacy_service)
        .await;
    assert_eq!(seeded.take_string().await.unwrap(), "hello:fixture-user");
    assert_eq!(persisted.saves.load(Ordering::SeqCst), 1);

    // `LegacySerializedStore` reconstructs entries via
    // `CachedEntry::new(...).with_outer_header_context(...)` without `.with_private_scope(true)`.
    // `Cache::new_private` must refuse to replay that un-namespaced legacy record even on an
    // identical anonymous key.
    let migrated = Service::new(
        Router::with_path("me")
            .hoop(Cache::new_private(
                persisted.clone(),
                |req: &mut Request, _: &Depot| {
                    let path = req.uri().path();
                    match req
                        .headers()
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                    {
                        Some(user) => Some(format!("user:{user}:{path}")),
                        None => Some(path.to_owned()),
                    }
                },
            ))
            .get(whoami_no_private_headers),
    );
    let mut anon = TestClient::get("http://localhost/me").send(&migrated).await;
    assert_eq!(anon.take_string().await.unwrap(), "hello:anon");
}

#[tokio::test]
async fn unscoped_new_private_completely_bypasses_custom_header_and_concurrent_coalescing() {
    let store = LegacySerializedStore::default();
    let barrier = Arc::new(Barrier::new(2));
    let b_handler = barrier.clone();

    #[derive(Clone)]
    struct ConcurrentWhoami(Arc<Barrier>);

    #[async_trait]
    impl Handler for ConcurrentWhoami {
        async fn handle(
            &self,
            req: &mut Request,
            _depot: &mut Depot,
            res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            // Both concurrent requests must reach the handler simultaneously, proving
            // singleflight miss coalescing was bypassed as well.
            tokio::time::timeout(Duration::from_secs(2), self.0.wait())
                .await
                .expect("unscoped Cache::new_private must not coalesce concurrent requests");
            let user = req
                .headers()
                .get("x-account")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("anon");
            res.render(format!("acct:{user}"));
        }
    }

    let service = Arc::new(Service::new(
        Router::new()
            .hoop(Cache::new_private(store.clone(), RequestIssuer::new()))
            .push(Router::with_path("custom").get(custom_header_account))
            .push(Router::with_path("concurrent").get(ConcurrentWhoami(b_handler))),
    ));

    let mut r1 = TestClient::get("http://localhost/custom")
        .add_header("x-account", "alice", true)
        .send(&*service)
        .await;
    assert_eq!(r1.take_string().await.unwrap(), "acct:alice");

    let mut r2 = TestClient::get("http://localhost/custom")
        .add_header("x-account", "bob", true)
        .send(&*service)
        .await;
    assert_eq!(r2.take_string().await.unwrap(), "acct:bob");

    let s1 = service.clone();
    let s2 = service.clone();
    let (mut c1, mut c2) = tokio::join!(
        async move {
            TestClient::get("http://localhost/concurrent")
                .add_header("x-account", "fixture-user", true)
                .send(&*s1)
                .await
        },
        async move {
            TestClient::get("http://localhost/concurrent")
                .send(&*s2)
                .await
        }
    );
    assert_eq!(c1.take_string().await.unwrap(), "acct:fixture-user");
    assert_eq!(c2.take_string().await.unwrap(), "acct:anon");
    assert_eq!(store.loads.load(Ordering::SeqCst), 0);
    assert_eq!(store.saves.load(Ordering::SeqCst), 0);
}
