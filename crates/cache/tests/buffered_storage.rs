//! Buffered response body storage and observation tests.
#![allow(missing_docs, clippy::unwrap_used)]

use std::collections::VecDeque;

use bytes::Bytes;
use salvo_cache::CachedBody;
use salvo_core::http::ResBody;

#[test]
fn one_large_chunk_keeps_shared_storage() {
    let bytes = Bytes::from(vec![9; 1024 * 1024]);
    let response = ResBody::Chunks(VecDeque::from([bytes.clone()]));
    let CachedBody::Once(cached) = CachedBody::try_from(&response).unwrap() else {
        panic!("single chunk should remain shared bytes")
    };
    assert_eq!(cached.as_ptr(), bytes.as_ptr());
    assert_eq!(cached.len(), bytes.len());
}

#[test]
fn compaction_is_bounded_and_preserves_large_chunk_bytes() {
    let bytes = Bytes::from(vec![7; 128 * 1024]);
    let chunks = VecDeque::from([bytes.slice(..65536), bytes.slice(65536..)]);
    let CachedBody::Chunks(cached) = CachedBody::try_from(&ResBody::Chunks(chunks)).unwrap() else {
        panic!("large response must not require a contiguous copy")
    };
    assert_eq!(cached[0].as_ptr(), bytes.as_ptr());
    assert_eq!(cached.iter().map(Bytes::len).sum::<usize>(), bytes.len());
}

#[test]
fn many_small_chunks_are_stored_once_without_changing_the_payload() {
    let response = ResBody::Chunks(VecDeque::from([
        Bytes::from_static(b"ab"),
        Bytes::new(),
        Bytes::from_static(b"cd"),
    ]));
    let CachedBody::Once(cached) = CachedBody::try_from(&response).unwrap() else {
        panic!("small fragmented response should compact")
    };
    assert_eq!(cached, "abcd");
}

#[test]
fn observed_buffered_bodies_remain_cacheable() {
    let observed_once = ResBody::from("cached-once").observe(|_| {}).observe(|_| {});
    assert_eq!(
        CachedBody::try_from(&observed_once).unwrap(),
        CachedBody::Once(Bytes::from_static(b"cached-once"))
    );

    let observed_chunks = ResBody::Chunks(VecDeque::from([
        Bytes::from_static(b"part1-"),
        Bytes::from_static(b"part2"),
    ]))
    .observe(|_| {});
    assert_eq!(
        CachedBody::try_from(&observed_chunks).unwrap(),
        CachedBody::Once(Bytes::from_static(b"part1-part2"))
    );
}

#[cfg(feature = "moka-store")]
#[tokio::test]
async fn cache_populates_from_observed_body_without_stealing_or_leaking_body_permits() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use salvo_cache::{Cache, MokaStore, RequestIssuer};
    use salvo_core::prelude::*;
    use salvo_core::test::{ResponseExt, TestClient};
    use tokio::sync::Semaphore;

    struct BodyPermitLimiter(Arc<Semaphore>);

    #[async_trait]
    impl Handler for BodyPermitLimiter {
        async fn handle(
            &self,
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            match self.0.clone().try_acquire_owned() {
                Ok(permit) => {
                    ctrl.call_next(req, depot, res).await;
                    let body = res.take_body();
                    res.body(body.observe(move |_| drop(permit)));
                }
                Err(_) => {
                    res.render(StatusError::too_many_requests());
                }
            }
        }
    }

    struct Origin(Arc<AtomicUsize>);

    #[async_trait]
    impl Handler for Origin {
        async fn handle(
            &self,
            req: &mut Request,
            _depot: &mut Depot,
            res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            res.render(format!("{}:{n}", req.uri().path()));
        }
    }

    let semaphore = Arc::new(Semaphore::new(1));
    let calls = Arc::new(AtomicUsize::new(0));
    let cache = Cache::new(
        MokaStore::builder()
            .time_to_live(Duration::from_secs(60))
            .build(),
        RequestIssuer::default(),
    );
    let service = Service::new(
        Router::new()
            .hoop(cache)
            .hoop(BodyPermitLimiter(semaphore.clone()))
            .push(Router::with_path("{slug}").get(Origin(calls.clone()))),
    );

    // 1. Leader miss acquires the single body permit; before consuming `leader`'s body,
    // the permit is still held on `leader.body` while the entry is already cached!
    let mut leader = TestClient::get("http://localhost/hot").send(&service).await;
    assert_eq!(leader.status_code, Some(StatusCode::OK));
    assert_eq!(semaphore.available_permits(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 2. Subsequent hit on `/hot` returns the cached response immediately without acquiring
    // or leaking permits, even while `leader` is still holding the sole permit!
    let mut hit = TestClient::get("http://localhost/hot").send(&service).await;
    assert_eq!(hit.status_code, Some(StatusCode::OK));
    assert_eq!(hit.take_string().await.unwrap(), "/hot:1");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(semaphore.available_permits(), 0);

    // 3. Meanwhile an uncached miss `/cold` sees 0 permits (429 Too Many Requests).
    let cold_blocked = TestClient::get("http://localhost/cold")
        .send(&service)
        .await;
    assert_eq!(
        cold_blocked.status_code,
        Some(StatusCode::TOO_MANY_REQUESTS)
    );

    // 4. Consuming `leader` finishes its `ObservedBody` and releases the permit cleanly.
    assert_eq!(leader.take_string().await.unwrap(), "/hot:1");
    assert_eq!(semaphore.available_permits(), 1);

    let mut cold_ok = TestClient::get("http://localhost/cold")
        .send(&service)
        .await;
    assert_eq!(cold_ok.status_code, Some(StatusCode::OK));
    assert_eq!(cold_ok.take_string().await.unwrap(), "/cold:2");
    assert_eq!(semaphore.available_permits(), 1);
}
