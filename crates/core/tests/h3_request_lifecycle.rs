//! HTTP/3 request tasks must remain owned by their connection.

#![cfg(all(feature = "quinn", feature = "server", feature = "server-handle"))]

use std::sync::Arc;
use std::time::Duration;

use bytes::Buf;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use salvo_core::conn::quinn::QuinnAcceptor;
use salvo_core::conn::rustls::{Keycert, RustlsConfig, default_crypto_provider};
use salvo_core::prelude::*;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(5);

struct OnDrop(mpsc::UnboundedSender<()>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

struct Waiting {
    entered: mpsc::UnboundedSender<()>,
    dropped: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
    abort: bool,
}

#[salvo_core::async_trait]
impl Handler for Waiting {
    async fn handle(
        &self,
        req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        let _on_drop = OnDrop(self.dropped.clone());
        self.entered.send(()).unwrap();
        self.release.notified().await;
        if self.abort {
            if req.uri().query() == Some("abort=1") {
                ctrl.conn().abort();
            } else {
                std::future::pending::<()>().await;
            }
        } else {
            res.render("done");
        }
    }
}

#[derive(Clone, Copy)]
enum Stop {
    Forceful,
    Disconnect,
    DisconnectDuringShutdown,
    GracefulTimeout,
    Graceful,
    HandlerAbort,
}

fn endpoints(idle_timeout: Option<Duration>) -> (quinn::Endpoint, quinn::Endpoint) {
    let mut server_config = RustlsConfig::new(
        Keycert::new()
            .cert(include_bytes!("../certs/cert.pem").as_slice())
            .key(include_bytes!("../certs/key.pem").as_slice()),
    )
    .build_quinn_config()
    .unwrap();
    if let Some(duration) = idle_timeout {
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(duration.try_into().expect("valid idle timeout")));
        server_config.transport_config(Arc::new(transport));
    }
    let endpoint = quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();

    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(include_bytes!("../certs/chain.pem")) {
        roots.add(certificate.unwrap()).unwrap();
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(default_crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client.set_default_client_config(config);
    (endpoint, client)
}

async fn requests_are_released(stop: Stop) {
    let (endpoint, client) = endpoints(None);
    let address = endpoint.local_addr().unwrap();
    let server = Server::new(QuinnAcceptor::new(
        endpoint,
        address,
        CancellationToken::new(),
    ));
    let handle = server.handle();
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (dropped_tx, mut dropped_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let mut server_task = tokio::spawn(server.try_serve(Router::new().get(Waiting {
        entered: entered_tx,
        dropped: dropped_tx,
        release: release.clone(),
        abort: matches!(stop, Stop::HandlerAbort),
    })));

    let connection = timeout(DEADLINE, client.connect(address, "testserver.com").unwrap())
        .await
        .unwrap()
        .unwrap();
    let (mut driver, mut sender) = timeout(
        DEADLINE,
        salvo_http3::client::new(salvo_http3::quinn::Connection::new(connection.clone())),
    )
    .await
    .unwrap()
    .unwrap();
    let driver_task = tokio::spawn(async move { driver.wait_idle().await });
    let mut streams = Vec::new();
    for index in 0..2 {
        let path = if index == 0 { "/?abort=1" } else { "/" };
        let mut stream = timeout(
            DEADLINE,
            sender.send_request(
                http::Request::get(format!("https://testserver.com{path}"))
                    .body(())
                    .unwrap(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        stream.finish().await.unwrap();
        streams.push(stream);
    }
    for _ in 0..2 {
        assert_eq!(
            timeout(DEADLINE, entered_rx.recv()).await.unwrap(),
            Some(())
        );
    }

    match stop {
        Stop::Forceful => handle.stop_forceful(),
        Stop::Disconnect => connection.close(0u32.into(), b"client disconnected"),
        Stop::DisconnectDuringShutdown => {
            handle.stop_graceful(None);
            assert!(
                timeout(Duration::from_millis(100), &mut server_task)
                    .await
                    .is_err()
            );
            assert!(dropped_rx.try_recv().is_err());
            connection.close(0u32.into(), b"client disconnected during drain");
        }
        Stop::GracefulTimeout => handle.stop_graceful(Some(Duration::from_millis(50))),
        Stop::HandlerAbort => release.notify_waiters(),
        Stop::Graceful => {
            handle.stop_graceful(None);
            assert!(
                timeout(Duration::from_millis(100), &mut server_task)
                    .await
                    .is_err(),
                "graceful shutdown must wait for accepted requests"
            );
            assert!(dropped_rx.try_recv().is_err());
            release.notify_waiters();
            for mut stream in streams.drain(..) {
                let response = timeout(DEADLINE, stream.recv_response())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = timeout(DEADLINE, async {
                    let mut body = Vec::new();
                    while let Some(mut data) = stream.recv_data().await.unwrap() {
                        body.extend_from_slice(&data.copy_to_bytes(data.remaining()));
                    }
                    body
                })
                .await
                .unwrap();
                assert_eq!(body, b"done");
            }
            // The peer has read every response and can now close its HTTP/3
            // session. Preserve the existing transport drain: finishing a local
            // request task does not mean QUIC has delivered all buffered data.
            drop(sender);
        }
    }

    for _ in 0..2 {
        assert_eq!(
            timeout(DEADLINE, dropped_rx.recv())
                .await
                .expect("connection termination must release every request"),
            Some(())
        );
    }
    if !matches!(
        stop,
        Stop::Graceful | Stop::DisconnectDuringShutdown | Stop::Forceful | Stop::GracefulTimeout
    ) {
        handle.stop_forceful();
    }
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    connection.close(0u32.into(), b"test complete");
    driver_task.abort();
}

#[tokio::test]
async fn first_request_on_a_new_connection_succeeds_after_idle_timeout() {
    #[handler]
    async fn hello() -> &'static str {
        "ok"
    }

    let (endpoint, client) = endpoints(Some(Duration::from_secs(1)));
    let address = endpoint.local_addr().expect("bound endpoint");
    let server = Server::new(QuinnAcceptor::new(
        endpoint,
        address,
        CancellationToken::new(),
    ));
    let handle = server.handle();
    let task = tokio::spawn(server.try_serve(Router::new().get(hello)));

    for round in 0..2 {
        let (connection, driver_task, _sender) = timeout(DEADLINE, async {
            let connection = client
                .connect(address, "testserver.com")
                .expect("connect")
                .await
                .expect("QUIC handshake");
            let (mut driver, mut sender) =
                salvo_http3::client::new(salvo_http3::quinn::Connection::new(connection.clone()))
                    .await
                    .expect("HTTP/3 handshake");
            let driver_task = tokio::spawn(async move { driver.wait_idle().await });
            let request = http::Request::get("https://testserver.com/")
                .body(())
                .expect("request");
            let mut stream = sender.send_request(request).await.expect("first request");
            stream.finish().await.expect("finish request");
            let response = stream.recv_response().await.expect("response headers");
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = Vec::new();
            while let Some(mut data) = stream.recv_data().await.expect("response body") {
                body.extend_from_slice(&data.copy_to_bytes(data.remaining()));
            }
            assert_eq!(body, b"ok");
            (connection, driver_task, sender)
        })
        .await
        .expect("first response before deadline");

        // Keep the sender alive until QUIC reports expiry. Dropping it here
        // would initiate a clean HTTP/3 shutdown instead of an idle timeout.
        if round == 0 {
            let reason = timeout(DEADLINE, connection.closed())
                .await
                .expect("idle timeout");
            assert!(
                matches!(reason, quinn::ConnectionError::TimedOut),
                "{reason:?}"
            );
        } else {
            connection.close(0u32.into(), b"test complete");
        }
        driver_task.abort();
    }
    handle.stop_forceful();
    timeout(DEADLINE, task)
        .await
        .expect("server shutdown")
        .expect("server task")
        .expect("serve");
}

#[tokio::test]
async fn forceful_stop_releases_h3_requests() {
    requests_are_released(Stop::Forceful).await;
}

#[tokio::test]
async fn peer_disconnect_releases_h3_requests() {
    requests_are_released(Stop::Disconnect).await;
}

#[tokio::test]
async fn graceful_timeout_releases_h3_requests() {
    requests_are_released(Stop::GracefulTimeout).await;
}

#[tokio::test]
async fn graceful_stop_drains_h3_requests() {
    requests_are_released(Stop::Graceful).await;
}

#[tokio::test]
async fn handler_abort_releases_other_h3_requests() {
    requests_are_released(Stop::HandlerAbort).await;
}

#[tokio::test]
async fn peer_disconnect_during_graceful_stop_releases_h3_requests() {
    requests_are_released(Stop::DisconnectDuringShutdown).await;
}

fn encode_varint(value: u64, out: &mut Vec<u8>) {
    if value < 64 {
        out.push(value as u8);
    } else if value < 16_384 {
        out.extend_from_slice(&((value as u16) | 0x4000).to_be_bytes());
    } else {
        out.extend_from_slice(&((value as u32) | 0x8000_0000).to_be_bytes());
    }
}

fn encode_qpack_literal(name: &str, value: &str, out: &mut Vec<u8>) {
    if name.len() < 7 {
        out.push(0x20 | name.len() as u8);
    } else {
        out.push(0x27);
        out.push((name.len() - 7) as u8);
    }
    out.extend_from_slice(name.as_bytes());
    out.push(value.len() as u8);
    out.extend_from_slice(value.as_bytes());
}

#[tokio::test]
async fn graceful_stop_drains_accepted_stream_still_resolving_headers_and_closes_connection() {
    #[handler]
    async fn hello() -> &'static str {
        "resolved-after-goaway"
    }

    let (endpoint, client) = endpoints(None);
    let address = endpoint.local_addr().unwrap();
    let server = Server::new(QuinnAcceptor::new(
        endpoint,
        address,
        CancellationToken::new(),
    ));
    let handle = server.handle();
    let server_task = tokio::spawn(server.try_serve(Router::new().get(hello)));

    timeout(DEADLINE, async {
        let connection = client
            .connect(address, "testserver.com")
            .unwrap()
            .await
            .unwrap();

        // Send minimal client control stream with empty SETTINGS so non-WT mode is active.
        let mut control = connection.open_uni().await.unwrap();
        control.write_all(&[0, 4, 0]).await.unwrap();

        let mut block = vec![0, 0];
        for (name, value) in [
            (":method", "GET"),
            (":scheme", "https"),
            (":authority", "testserver.com"),
            (":path", "/"),
        ] {
            encode_qpack_literal(name, value, &mut block);
        }
        let mut headers = vec![1];
        encode_varint(block.len() as u64, &mut headers);
        headers.extend_from_slice(&block);

        // Open request stream 0 and write partial HEADERS so the server accepts it into
        // `resolving`.
        let (mut send, mut receive) = connection.open_bi().await.unwrap();
        send.write_all(&headers[..headers.len() - 1]).await.unwrap();

        // Wait until the server sends its control stream (connection loop active), then trigger
        // graceful stop.
        let _server_control = connection.accept_uni().await.unwrap();
        tokio::task::yield_now().await;
        handle.stop_graceful(None);
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Complete HEADERS after GOAWAY; `resolving` must still be driven to completion!
        send.write_all(&headers[headers.len() - 1..]).await.unwrap();
        send.finish().unwrap();

        let raw_response = receive.read_to_end(4096).await.unwrap();
        assert!(
            raw_response.ends_with(b"resolved-after-goaway"),
            "expected full response body from drained resolving stream, got {raw_response:?}"
        );

        // Once resolving and requests drain, graceful shutdown must close the QUIC connection.
        let close_reason = connection.closed().await;
        assert!(
            matches!(close_reason, quinn::ConnectionError::ApplicationClosed(_)),
            "expected graceful application close, got {close_reason:?}"
        );
    })
    .await
    .expect("graceful drain of resolving stream timed out");

    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
