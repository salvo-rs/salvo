#![allow(clippy::unwrap_used)]
//! Passive renewal must preserve data written by an independent request.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use salvo_core::http::header::{COOKIE, SET_COOKIE};
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_session::{
    MemoryStore, Session, SessionDepotExt, SessionHandler, SessionStore, SessionStoreAuth,
};

#[derive(Clone)]
struct RenewalStore {
    inner: MemoryStore,
    cookie: String,
    stores: Arc<AtomicUsize>,
    touches: Arc<AtomicUsize>,
}

impl SessionStore for RenewalStore {
    fn capabilities(&self) -> saysion::StoreCapabilities {
        self.inner.capabilities()
    }

    async fn load_session(&self, cookie: String) -> saysion::Result<Option<Session>> {
        self.inner.load_session(cookie).await
    }

    async fn store_session(&self, session: Session) -> saysion::Result<Option<String>> {
        self.stores.fetch_add(1, Ordering::SeqCst);
        self.inner.store_session(session).await
    }

    async fn touch_session(&self, session: Session) -> saysion::Result<Option<String>> {
        self.touches.fetch_add(1, Ordering::SeqCst);
        // Model a database's metadata-only update: renew the latest stored
        // record, rather than overwriting it with the request's stale data.
        let mut current = self
            .inner
            .load_session(self.cookie.clone())
            .await?
            .ok_or(saysion::SessionConflict)?;
        assert_eq!(session.id(), current.id());
        current.set_expiry(session.expiry().expect("middleware configured a TTL"));
        self.inner.store_session(current).await
    }

    async fn destroy_session(&self, session: Session) -> saysion::Result {
        self.inner.destroy_session(session).await
    }

    async fn clear_store(&self) -> saysion::Result {
        self.inner.clear_store().await
    }
}

impl SessionStoreAuth for RenewalStore {}

async fn seeded_store() -> RenewalStore {
    let inner = MemoryStore::new();
    let mut session = Session::new();
    session.insert("value", 1_u64).unwrap();
    session.set_principal("alice");
    session.expire_in(Duration::from_secs(60));
    let cookie = inner.store_session(session).await.unwrap().unwrap();
    RenewalStore {
        inner,
        cookie,
        stores: Arc::default(),
        touches: Arc::default(),
    }
}

fn cookie_pair(response: &Response) -> &str {
    response.headers()[SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
}

#[tokio::test]
async fn passive_renewal_preserves_concurrent_data_and_principal_changes() {
    for save_unchanged in [true, false] {
        let store = seeded_store().await;
        let old_expiry = store
            .load_session(store.cookie.clone())
            .await
            .unwrap()
            .unwrap()
            .expiry();
        let handler = SessionHandler::without_signing(store.clone())
            .save_unchanged(save_unchanged)
            .build()
            .unwrap();
        let service = Service::new(
            Router::new()
                .hoop(handler)
                .get(ConcurrentWrite(store.clone())),
        );
        let mut response = TestClient::get("http://localhost/")
            .add_header(COOKIE, format!("salvo.session.id={}", store.cookie), true)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "read:1");
        assert!(!response.headers().contains_key(SET_COOKIE));
        let saved = store
            .load_session(store.cookie.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.get::<u64>("value"), Some(2));
        assert_eq!(saved.principal().as_deref(), Some("bob"));
        assert!(saved.expiry() > old_expiry);
        assert_eq!(store.touches.load(Ordering::SeqCst), 1);
        assert_eq!(store.stores.load(Ordering::SeqCst), 0);
    }
}

struct ConcurrentWrite(RenewalStore);

#[async_trait]
impl Handler for ConcurrentWrite {
    async fn handle(
        &self,
        _req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let value = depot.session().unwrap().get::<u64>("value").unwrap();
        // Another request commits after middleware has loaded its snapshot.
        let mut concurrent = self
            .0
            .load_session(self.0.cookie.clone())
            .await
            .unwrap()
            .unwrap();
        concurrent.insert("value", 2_u64).unwrap();
        concurrent.set_principal("bob");
        self.0.inner.store_session(concurrent).await.unwrap();
        res.render(format!("read:{value}"));
    }
}

#[handler]
async fn edit(req: &mut Request, depot: &mut Depot) -> &'static str {
    let session = depot.session_mut().unwrap();
    match req.uri().path() {
        "/data" => session.insert("value", 3_u64).unwrap(),
        "/principal" => session.set_principal("carol"),
        "/expiry" => session.expire_in(Duration::from_secs(120)),
        "/rotate" => session.regenerate(),
        "/replace" => {
            let mut replacement = Session::new();
            replacement.insert("replacement", true).unwrap();
            depot.set_session(replacement);
        }
        _ => {}
    }
    "ok"
}

#[tokio::test]
async fn new_and_explicitly_modified_sessions_use_full_saves() {
    for path in ["new", "data", "principal", "expiry", "rotate", "replace"] {
        let store = seeded_store().await;
        let handler = SessionHandler::without_signing(store.clone())
            .build()
            .unwrap();
        let service = Service::new(Router::with_path("{*path}").hoop(handler).get(edit));
        let mut request = TestClient::get(format!("http://localhost/{path}"));
        if path != "new" {
            request =
                request.add_header(COOKIE, format!("salvo.session.id={}", store.cookie), true);
        }
        let response = request.send(&service).await;
        assert_eq!(response.status_code, Some(StatusCode::OK), "{path}");
        assert_eq!(store.touches.load(Ordering::SeqCst), 0, "{path}");
        assert_eq!(store.stores.load(Ordering::SeqCst), 1, "{path}");
        let cookie = if response.headers().contains_key(SET_COOKIE) {
            cookie::Cookie::parse_encoded(cookie_pair(&response))
                .unwrap()
                .value()
                .to_owned()
        } else {
            store.cookie.clone()
        };
        let saved = store.load_session(cookie).await.unwrap().unwrap();
        match path {
            "data" => assert_eq!(saved.get::<u64>("value"), Some(3)),
            "principal" => assert_eq!(saved.principal().as_deref(), Some("carol")),
            "replace" => assert_eq!(saved.get::<bool>("replacement"), Some(true)),
            "rotate" => assert!(
                store
                    .load_session(store.cookie.clone())
                    .await
                    .unwrap()
                    .is_none()
            ),
            _ => {}
        }
    }
}
