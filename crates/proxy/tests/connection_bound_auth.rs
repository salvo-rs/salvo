//! Pooled transports must reject connection-bound credentials before contacting the origin.
#![cfg(any(feature = "hyper-client", feature = "reqwest-client"))]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use salvo_core::conn::{Acceptor, Listener};
use salvo_core::http::header::{AUTHORIZATION, CONNECTION, HeaderValue, UPGRADE};
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_proxy::{Client, Proxy};

struct Origin(Arc<AtomicUsize>);

#[async_trait]
impl Handler for Origin {
    async fn handle(&self, req: &mut Request, _: &mut Depot, res: &mut Response, _: &mut FlowCtrl) {
        self.0.fetch_add(1, Ordering::SeqCst);
        let value = req
            .headers()
            .get(AUTHORIZATION)
            .map_or("anonymous", |v| v.to_str().expect("ASCII test credential"));
        res.render(value.to_owned());
    }
}

async fn check_transport(client: impl Client + Clone) {
    let calls = Arc::new(AtomicUsize::new(0));
    let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
    let address = acceptor.holdings()[0]
        .local_addr
        .clone()
        .into_std()
        .expect("TCP listener must have an IP address");
    let origin = Router::new().goal(Origin(calls.clone()));
    let server = tokio::spawn(async move { Server::new(acceptor).serve(origin).await });
    let upstream = format!("http://{address}");
    let http2 = hyper::Request::get(&upstream)
        .version(hyper::Version::HTTP_2)
        .header(AUTHORIZATION, "Negotiate token")
        .body(salvo_core::http::ReqBody::None)
        .expect("valid HTTP/2 request");
    assert_eq!(
        client
            .execute(http2, None)
            .await
            .expect("local rejection")
            .status(),
        StatusCode::BAD_REQUEST
    );
    let stripped = Service::new(
        Router::new()
            .goal(Proxy::new(upstream.clone(), client.clone()).strip_authorization_header(true)),
    );
    let service = Service::new(
        Router::new().goal(Proxy::new(upstream, client).strict_path_normalization(false)),
    );
    let request = || TestClient::get("http://gateway.test/").build();

    for value in ["NTLM", "NEGOTIATE token", " \tnTlM\ttoken"] {
        let mut req = request();
        req.headers_mut()
            .append(AUTHORIZATION, HeaderValue::from_static(value));
        assert_eq!(
            service.handle(req).await.status_code,
            Some(StatusCode::BAD_REQUEST)
        );
    }
    let mut upgrade = request();
    let mut headers = upgrade.headers_mut();
    headers.append(AUTHORIZATION, HeaderValue::from_static("Bearer example"));
    headers.append(AUTHORIZATION, HeaderValue::from_static("Negotiate token"));
    headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    drop(headers);
    assert_eq!(
        service.handle(upgrade).await.status_code,
        Some(StatusCode::BAD_REQUEST)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    for value in [
        "Bearer example",
        "Basic ZXhhbXBsZQ==",
        "NegotiateOther token",
    ] {
        let mut req = request();
        req.headers_mut()
            .insert(AUTHORIZATION, HeaderValue::from_static(value));
        let mut response = service.handle(req).await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(
            response.take_string().await.expect("echoed credential"),
            value
        );
    }
    // `Connection: authorization` must not strip protected `Authorization` headers,
    // so connection-bound `Negotiate` credentials are still rejected locally.
    let mut conn_nominated = request();
    conn_nominated
        .headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static("Negotiate token"));
    conn_nominated
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("authorization"));
    assert_eq!(
        service.handle(conn_nominated).await.status_code,
        Some(StatusCode::BAD_REQUEST)
    );

    // Explicit `Proxy::strip_authorization_header(true)` still removes `Authorization`
    // before forwarding so the upstream sees an anonymous request.
    let mut req = request();
    req.headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static("Negotiate token"));
    let mut response = stripped.handle(req).await;
    assert_eq!(response.status_code, Some(StatusCode::OK));
    assert_eq!(
        response.take_string().await.expect("origin response"),
        "anonymous"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    server.abort();
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn hyper_auth_policy() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    check_transport(salvo_proxy::HyperClient::default()).await;
}

#[cfg(feature = "reqwest-client")]
#[tokio::test]
async fn reqwest_auth_policy() {
    #[cfg(feature = "ring")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("local HTTP client");
    check_transport(salvo_proxy::ReqwestClient::new(client)).await;
}
