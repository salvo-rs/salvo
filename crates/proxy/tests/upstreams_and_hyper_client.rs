//! Tests for `RoundRobinUpstreams`, `HealthAwareUpstreams`, `Upstreams::report_result`,
//! `HyperClient::try_default`, and `HyperClient::with_upgrade_client`.
#![allow(missing_docs, clippy::unwrap_used)]

#[cfg(feature = "hyper-client")]
use std::convert::Infallible;
#[cfg(feature = "hyper-client")]
use std::sync::Arc;
#[cfg(feature = "hyper-client")]
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::time::Duration;

#[cfg(feature = "hyper-client")]
use salvo_core::http::{ReqBody, ResBody, StatusCode};
use salvo_core::prelude::*;
#[cfg(feature = "hyper-client")]
use salvo_core::rt::tokio::TokioIo;
#[cfg(feature = "hyper-client")]
use salvo_core::test::{ResponseExt, TestClient};
#[cfg(feature = "hyper-client")]
use salvo_proxy::{Client, Proxy};
use salvo_proxy::{HealthAwareUpstreams, RoundRobinUpstreams, Upstreams};

#[cfg(feature = "hyper-client")]
struct BackgroundTask(tokio::task::JoinHandle<()>);
#[cfg(feature = "hyper-client")]
impl Drop for BackgroundTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(feature = "hyper-client")]
async fn spawn_controllable_upstream(
    label: &'static str,
    status: Arc<AtomicU16>,
    delay_ms: Arc<AtomicUsize>,
    hits: Arc<AtomicUsize>,
) -> (String, BackgroundTask) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = BackgroundTask(tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let status = Arc::clone(&status);
            let delay_ms = Arc::clone(&delay_ms);
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |_req: hyper::Request<hyper::body::Incoming>| {
                        let code = status.load(Ordering::SeqCst);
                        let sleep_ms = delay_ms.load(Ordering::SeqCst);
                        hits.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if sleep_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(sleep_ms as u64)).await;
                            }
                            Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::from_u16(code).unwrap())
                                    .body(ResBody::from(label))
                                    .unwrap(),
                            )
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    }));
    (format!("http://{addr}"), task)
}

#[tokio::test]
async fn round_robin_upstreams_rotates_deterministically() {
    let empty = RoundRobinUpstreams::new(Vec::<String>::new());
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert!(empty.elect(&Request::new(), &Depot::new()).await.is_err());

    let rr = RoundRobinUpstreams::new(["http://node-a", "http://node-b", "http://node-c"]);
    assert_eq!(rr.len(), 3);
    assert!(!rr.is_empty());
    assert_eq!(rr.upstreams().len(), 3);

    let cloned = rr.clone();
    let req = Request::new();
    let depot = Depot::new();
    let mut elected = Vec::new();
    for i in 0..6 {
        let selector = if i % 2 == 0 { &rr } else { &cloned };
        elected.push(selector.elect(&req, &depot).await.unwrap().to_owned());
    }
    assert_eq!(
        elected,
        vec![
            "http://node-a",
            "http://node-b",
            "http://node-c",
            "http://node-a",
            "http://node-b",
            "http://node-c",
        ]
    );
}

#[tokio::test]
async fn health_aware_upstreams_fallback_to_least_recently_failed_preventing_blackout() {
    let empty = HealthAwareUpstreams::new(Vec::<&str>::new());
    assert!(empty.is_empty());
    assert!(empty.elect(&Request::new(), &Depot::new()).await.is_err());

    let upstreams = HealthAwareUpstreams::new(["http://n1", "http://n2", "http://n3"])
        .failure_threshold(2)
        .ejection_duration(Duration::from_millis(80));
    assert_eq!(upstreams.configured_failure_threshold(), 2);
    assert_eq!(
        upstreams.configured_ejection_duration(),
        Duration::from_millis(80)
    );

    let req = Request::new();
    let depot = Depot::new();

    // Single failure followed by success resets consecutive failures and never ejects.
    upstreams.report_result("http://n1", false);
    assert!(!upstreams.is_ejected("http://n1"));
    upstreams.report_result("http://n1", true);
    upstreams.report_result("http://n1", false);
    assert!(!upstreams.is_ejected("http://n1"));

    // Second consecutive failure ejects n1 (oldest failure).
    upstreams.report_result("http://n1", false);
    assert!(upstreams.is_ejected("http://n1"));

    // Only n2 and n3 are elected while n1 is ejected.
    for _ in 0..6 {
        let chosen = upstreams.elect(&req, &depot).await.unwrap();
        assert!(
            chosen == "http://n2" || chosen == "http://n3",
            "chosen={chosen}"
        );
    }

    // Eject n2 slightly later, then n3 slightly later still -> all 3 nodes ejected!
    tokio::time::sleep(Duration::from_millis(5)).await;
    upstreams.report_result("http://n2", false);
    upstreams.report_result("http://n2", false);
    tokio::time::sleep(Duration::from_millis(5)).await;
    upstreams.report_result("http://n3", false);
    upstreams.report_result("http://n3", false);
    assert!(upstreams.is_ejected("http://n1"));
    assert!(upstreams.is_ejected("http://n2"));
    assert!(upstreams.is_ejected("http://n3"));

    // All nodes ejected -> falls back to least-recently-failed (`http://n1`), zero blackout!
    assert_eq!(upstreams.elect(&req, &depot).await.unwrap(), "http://n1");

    // If n1 recovers on that fallback attempt, it immediately becomes healthy again.
    upstreams.report_result("http://n1", true);
    assert!(!upstreams.is_ejected("http://n1"));
    assert_eq!(upstreams.elect(&req, &depot).await.unwrap(), "http://n1");

    // After cooldown expires, n2 and n3 also re-enter rotation automatically.
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert!(!upstreams.is_ejected("http://n2"));
    assert!(!upstreams.is_ejected("http://n3"));
}

#[tokio::test]
async fn health_aware_upstreams_distributes_evenly_across_healthy_nodes_when_subset_ejected() {
    let req = Request::new();
    let depot = Depot::new();

    // Case 1: Contiguous leading block of ejected nodes `[F0, F1, F2, A, B]`
    // must NOT bias traffic onto `A` (must alternate `A, B, A, B...` 50/50).
    let contiguous = HealthAwareUpstreams::new([
        "http://f0",
        "http://f1",
        "http://f2",
        "http://a",
        "http://b",
    ])
    .failure_threshold(1)
    .ejection_duration(Duration::from_secs(60));
    for failed in ["http://f0", "http://f1", "http://f2"] {
        contiguous.report_result(failed, false);
        assert!(contiguous.is_ejected(failed));
    }

    let mut count_a = 0usize;
    let mut count_b = 0usize;
    for i in 0..100 {
        let chosen = contiguous.elect(&req, &depot).await.unwrap();
        let expected = if i % 2 == 0 { "http://a" } else { "http://b" };
        assert_eq!(chosen, expected, "iteration {i} broke round-robin");
        if chosen == "http://a" {
            count_a += 1;
        } else if chosen == "http://b" {
            count_b += 1;
        }
    }
    assert_eq!(count_a, 50);
    assert_eq!(count_b, 50);

    // Case 2: Interleaved ejected nodes `[F0, A, F1, B, F2, C]`
    // must rotate `A, B, C, A, B, C...` evenly (30 each over 90 elections).
    let interleaved = HealthAwareUpstreams::new([
        "http://f0",
        "http://a",
        "http://f1",
        "http://b",
        "http://f2",
        "http://c",
    ])
    .failure_threshold(1)
    .ejection_duration(Duration::from_secs(60));
    for failed in ["http://f0", "http://f1", "http://f2"] {
        interleaved.report_result(failed, false);
        assert!(interleaved.is_ejected(failed));
    }

    let mut counts = [0usize; 3];
    let expected_cycle = ["http://a", "http://b", "http://c"];
    for i in 0..90 {
        let chosen = interleaved.elect(&req, &depot).await.unwrap();
        assert_eq!(chosen, expected_cycle[i % 3], "iteration {i} mismatch");
        match chosen {
            "http://a" => counts[0] += 1,
            "http://b" => counts[1] += 1,
            "http://c" => counts[2] += 1,
            other => panic!("unexpected upstream elected: {other}"),
        }
    }
    assert_eq!(counts, [30, 30, 30]);

    // Case 3: > 16 healthy nodes (`20` nodes with `3` ejected -> `17` healthy nodes)
    // exercises `overflow_healthy` beyond the 16-slot stack buffer.
    let all_nodes: Vec<String> = (0..20).map(|i| format!("http://node-{i}")).collect();
    let large = HealthAwareUpstreams::new(all_nodes.iter().cloned())
        .failure_threshold(1)
        .ejection_duration(Duration::from_secs(60));
    let ejected_indices = [0usize, 5, 16];
    for idx in ejected_indices {
        large.report_result(&all_nodes[idx], false);
        assert!(large.is_ejected(&all_nodes[idx]));
    }
    let expected_healthy: Vec<String> = (0..20)
        .filter(|idx| !ejected_indices.contains(idx))
        .map(|idx| all_nodes[idx].clone())
        .collect();
    assert_eq!(expected_healthy.len(), 17);

    let mut per_healthy_hits = vec![0usize; expected_healthy.len()];
    for i in 0..(expected_healthy.len() * 4) {
        let chosen = large.elect(&req, &depot).await.unwrap();
        let slot = i % expected_healthy.len();
        assert_eq!(
            chosen, expected_healthy[slot],
            "large cluster iteration {i}"
        );
        per_healthy_hits[slot] += 1;
    }
    assert!(per_healthy_hits.iter().all(|&hits| hits == 4));
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn proxy_reports_status_timeouts_and_transport_errors_to_health_aware_upstreams() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let status_a = Arc::new(AtomicU16::new(503));
    let delay_a = Arc::new(AtomicUsize::new(0));
    let hits_a = Arc::new(AtomicUsize::new(0));
    let (url_a, _task_a) =
        spawn_controllable_upstream("node-a", status_a.clone(), delay_a.clone(), hits_a).await;

    let status_b = Arc::new(AtomicU16::new(200));
    let delay_b = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));
    let (url_b, _task_b) =
        spawn_controllable_upstream("node-b", status_b.clone(), delay_b.clone(), hits_b).await;

    // Spawn an upstream that accepts TCP and immediately closes without sending HTTP bytes
    // so transport failure (`502 Bad Gateway`) completes immediately on both Windows and Unix
    // without waiting on Windows SYN retransmission timers.
    let reset_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_url = format!("http://{}", reset_listener.local_addr().unwrap());
    let _reset_task = BackgroundTask(tokio::spawn(async move {
        while let Ok((stream, _)) = reset_listener.accept().await {
            drop(stream);
        }
    }));

    let health = HealthAwareUpstreams::new([url_a.clone(), dead_url.clone(), url_b.clone()])
        .failure_threshold(1)
        .ejection_duration(Duration::from_secs(10));

    let client = salvo_proxy::HyperClient::try_default().unwrap();
    let proxy =
        Proxy::new(health.clone(), client).response_timeout(Some(Duration::from_millis(80)));
    let service = Service::new(Router::with_path("{**rest}").goal(proxy));

    // Request 1 (ticket = 0, 3 healthy) hits url_a -> 503 Service Unavailable -> url_a ejected!
    let r1 = TestClient::get("http://gateway.test/ping")
        .send(&service)
        .await;
    assert_eq!(r1.status_code, Some(StatusCode::SERVICE_UNAVAILABLE));
    assert!(health.is_ejected(&url_a));

    // Request 2 (ticket = 1, 2 remaining non-ejected `[dead_url, url_b]`, 1 % 2 == 1) hits url_b!
    let mut r2 = TestClient::get("http://gateway.test/ping")
        .send(&service)
        .await;
    assert_eq!(r2.status_code, Some(StatusCode::OK));
    assert_eq!(r2.take_string().await.unwrap(), "node-b");
    assert!(!health.is_ejected(&dead_url));

    // Request 3 (ticket = 2, 2 % 2 == 0) hits dead_url -> transport error (502 Bad Gateway) ->
    // dead_url ejected!
    let r3 = TestClient::get("http://gateway.test/ping")
        .send(&service)
        .await;
    assert_eq!(r3.status_code, Some(StatusCode::BAD_GATEWAY));
    assert!(health.is_ejected(&dead_url));

    // Subsequent requests route cleanly to healthy url_b!
    for _ in 0..4 {
        let mut r = TestClient::get("http://gateway.test/ping")
            .send(&service)
            .await;
        assert_eq!(r.status_code, Some(StatusCode::OK));
        assert_eq!(r.take_string().await.unwrap(), "node-b");
    }

    // 404 from url_b is an application response, NOT an upstream outage -> must NOT eject url_b!
    status_b.store(404, Ordering::SeqCst);
    let r_404 = TestClient::get("http://gateway.test/missing")
        .send(&service)
        .await;
    assert_eq!(r_404.status_code, Some(StatusCode::NOT_FOUND));
    assert!(!health.is_ejected(&url_b));

    // Response timeout (504) DOES mark url_b unhealthy!
    status_b.store(200, Ordering::SeqCst);
    delay_b.store(250, Ordering::SeqCst);
    let r_timeout = TestClient::get("http://gateway.test/slow")
        .send(&service)
        .await;
    assert_eq!(r_timeout.status_code, Some(StatusCode::GATEWAY_TIMEOUT));
    assert!(health.is_ejected(&url_b));
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn hyper_client_with_upgrade_client_routes_upgrades_to_dedicated_client() {
    use hyper_rustls::HttpsConnectorBuilder;
    use hyper_util::client::legacy::Client as HyperUtilClient;
    use hyper_util::rt::TokioExecutor;
    use tokio::io::AsyncReadExt;

    async fn offers_h2(client: &impl Client, upgrade: bool) -> bool {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut request =
            hyper::Request::builder().uri(format!("https://{}/", listener.local_addr().unwrap()));
        if upgrade {
            request = request
                .header("connection", "upgrade")
                .header("upgrade", "websocket");
        }
        let request = request.body(ReqBody::None).unwrap();
        let read_offer = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut acceptor = rustls::server::Acceptor::default();
            let mut buffer = [0; 4096];
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                assert_ne!(read, 0);
                let mut input = &buffer[..read];
                while !input.is_empty() {
                    assert_ne!(acceptor.read_tls(&mut input).unwrap(), 0);
                    if let Some(accepted) = acceptor.accept().unwrap() {
                        return accepted
                            .client_hello()
                            .alpn()
                            .is_some_and(|mut protocols| protocols.any(|p| p == b"h2"));
                    }
                }
            }
        };
        tokio::select! {
            offer = read_offer => offer,
            _ = client.execute(request, None) => panic!("client exited before TLS ClientHello"),
            _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("timed out waiting for TLS ClientHello"),
        }
    }

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let h2_connector = HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(provider.clone())
        .unwrap()
        .https_or_http()
        .enable_all_versions()
        .build();
    let h1_connector = HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(provider)
        .unwrap()
        .https_or_http()
        .enable_http1()
        .build();

    let h2_client = HyperUtilClient::builder(TokioExecutor::new()).build(h2_connector);
    let h1_upgrade_client = HyperUtilClient::builder(TokioExecutor::new()).build(h1_connector);

    // Without `with_upgrade_client`, custom `HyperClient::new` offers h2 even on Upgrade requests.
    let without_upgrade = salvo_proxy::HyperClient::new(h2_client.clone());
    assert!(offers_h2(&without_upgrade, true).await);

    // With `with_upgrade_client`, ordinary requests still offer h2 while Upgrade requests use
    // HTTP/1.1!
    let with_upgrade =
        salvo_proxy::HyperClient::new(h2_client).with_upgrade_client(h1_upgrade_client);
    assert!(offers_h2(&with_upgrade, false).await);
    assert!(!offers_h2(&with_upgrade, true).await);

    // Also verify `Proxy::try_use_hyper_client` succeeds cleanly.
    let _proxy = Proxy::try_use_hyper_client("https://example.com").unwrap();
}
