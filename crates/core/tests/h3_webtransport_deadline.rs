//! WebTransport session-establishment deadline and connection teardown guarantees.
#![cfg(all(feature = "quinn", feature = "server", feature = "server-handle"))]
#![allow(clippy::unwrap_used)]

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use salvo_core::conn::quinn::QuinnAcceptor;
use salvo_core::conn::rustls::{Keycert, RustlsConfig, default_crypto_provider};
use salvo_core::fuse::FuseConfig;
use salvo_core::prelude::*;
use salvo_core::proto::webtransport::server::AcceptedBi;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(5);
const H3_SETTINGS_ERROR_CODE: u64 = 0x0109;
const H3_REQUEST_CANCELLED_CODE: u64 = 0x010c;

fn varint(value: u64, out: &mut Vec<u8>) {
    if value < 64 {
        out.push(value as u8);
    } else if value < 16_384 {
        out.extend_from_slice(&((value as u16) | 0x4000).to_be_bytes());
    } else {
        out.extend_from_slice(&((value as u32) | 0x8000_0000).to_be_bytes());
    }
}

fn literal(name: &str, value: &str, out: &mut Vec<u8>) {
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

async fn read_varint(stream: &mut quinn::RecvStream) -> u64 {
    let first = stream.read_u8().await.unwrap();
    let mut value = u64::from(first & 0x3f);
    for _ in 1..(1 << (first >> 6)) {
        value = (value << 8) | u64::from(stream.read_u8().await.unwrap());
    }
    value
}

fn encode_wt_connect_headers() -> Vec<u8> {
    let mut block = vec![0, 0];
    for (name, value) in [
        (":method", "CONNECT"),
        (":scheme", "https"),
        (":authority", "testserver.com"),
        (":path", "/wt"),
        (":protocol", "webtransport"),
    ] {
        literal(name, value, &mut block);
    }
    let mut headers = vec![1];
    varint(block.len() as u64, &mut headers);
    headers.extend_from_slice(&block);
    headers
}

fn encode_get_headers(path: &str) -> Vec<u8> {
    let mut block = vec![0, 0];
    for (name, value) in [
        (":method", "GET"),
        (":scheme", "https"),
        (":authority", "testserver.com"),
        (":path", path),
    ] {
        literal(name, value, &mut block);
    }
    let mut headers = vec![1];
    varint(block.len() as u64, &mut headers);
    headers.extend_from_slice(&block);
    headers
}

fn encode_wt_control_settings() -> Vec<u8> {
    let mut settings = Vec::new();
    for (id, value) in [(0x08, 1), (0x33, 1), (0x2b60_3742, 1), (0x2b60_3743, 1)] {
        varint(id, &mut settings);
        varint(value, &mut settings);
    }
    let mut control_wire = vec![0, 4];
    varint(settings.len() as u64, &mut control_wire);
    control_wire.extend_from_slice(&settings);
    control_wire
}

fn server_acceptor() -> (QuinnAcceptor, SocketAddr) {
    let server_config = RustlsConfig::new(
        Keycert::new()
            .cert(include_bytes!("../certs/cert.pem").as_slice())
            .key(include_bytes!("../certs/key.pem").as_slice()),
    )
    .build_quinn_config()
    .unwrap();
    let endpoint_quic =
        quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let address = endpoint_quic.local_addr().unwrap();
    (
        QuinnAcceptor::new(endpoint_quic, address, CancellationToken::new()),
        address,
    )
}

async fn connect_client(address: SocketAddr) -> (quinn::Endpoint, quinn::Connection) {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(include_bytes!("../certs/chain.pem")) {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(default_crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    )));
    let connection = client
        .connect(address, "testserver.com")
        .unwrap()
        .await
        .unwrap();
    (client, connection)
}

#[tokio::test]
async fn delayed_settings_succeeds_and_long_lived_session_exceeds_handshake_timeout() {
    struct DelayedAcceptHandler {
        entering: Arc<Notify>,
    }

    #[salvo_core::async_trait]
    impl Handler for DelayedAcceptHandler {
        async fn handle(
            &self,
            req: &mut Request,
            _depot: &mut Depot,
            _res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            self.entering.notify_one();
            let session = req
                .web_transport_mut()
                .await
                .expect("delayed SETTINGS within deadline should succeed");
            let Some(AcceptedBi::BidiStream(id, mut stream)) =
                session.incoming().accept_bi().await.unwrap()
            else {
                panic!("expected WebTransport bidirectional stream");
            };
            assert_eq!(id, session.session_id());
            let mut payload = Vec::new();
            stream.read_to_end(&mut payload).await.unwrap();
            assert_eq!(payload, b"still-alive");
            stream.write_all(b"echo:still-alive").await.unwrap();
            stream.shutdown().await.unwrap();
        }
    }

    let handshake_timeout = Duration::from_millis(300);
    let entering = Arc::new(Notify::new());
    let (acceptor, address) = server_acceptor();
    let server = Server::new(acceptor)
        .fuse_config(FuseConfig::default().with_web_transport_handshake_timeout(handshake_timeout));
    let handle = server.handle();
    let server_task = tokio::spawn(server.try_serve(Router::with_path("wt").goal(
        DelayedAcceptHandler {
            entering: entering.clone(),
        },
    )));

    let result = timeout(DEADLINE, async {
        let (_client, connection) = connect_client(address).await;

        // Receive server SETTINGS so the HTTP/3 connection loop is active.
        let mut server_control = connection.accept_uni().await.unwrap();
        assert_eq!(read_varint(&mut server_control).await, 0);

        // Send WebTransport CONNECT HEADERS *before* opening a client control stream or sending
        // SETTINGS.
        let (_connect_send, mut connect_recv) = connection.open_bi().await.unwrap();
        // Wait: keep `_connect_send` open for the session's lifetime!
        let mut connect_send = _connect_send;
        assert_eq!(connect_send.id().index(), 0);
        connect_send
            .write_all(&encode_wt_connect_headers())
            .await
            .unwrap();

        // Confirm the handler has entered `web_transport_mut()`, then delay SETTINGS, staying
        // within the 300ms handshake deadline.
        entering.notified().await;
        tokio::time::sleep(Duration::from_millis(70)).await;

        let mut control = connection.open_uni().await.unwrap();
        control
            .write_all(&encode_wt_control_settings())
            .await
            .unwrap();

        // Read the HEADERS response frame on the CONNECT stream confirming 200 OK acceptance.
        assert_eq!(read_varint(&mut connect_recv).await, 1);
        let resp_headers_len = read_varint(&mut connect_recv).await as usize;
        let mut resp_headers = vec![0; resp_headers_len];
        connect_recv.read_exact(&mut resp_headers).await.unwrap();

        // Sleep longer than `handshake_timeout` (400ms > 300ms) after session establishment to
        // verify that the establishment timer was disarmed and long-lived sessions are unaffected.
        tokio::time::sleep(Duration::from_millis(400)).await;

        let (mut wt_send, mut wt_recv) = connection.open_bi().await.unwrap();
        wt_send
            .write_all(&[
                0x40, 0x41, 0, b's', b't', b'i', b'l', b'l', b'-', b'a', b'l', b'i', b'v', b'e',
            ])
            .await
            .unwrap();
        wt_send.finish().unwrap();
        let echoed = wt_recv.read_to_end(64).await.unwrap();
        connection.close(0u32.into(), b"done");
        echoed
    })
    .await;

    handle.stop_forceful();
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        result.expect("delayed SETTINGS or post-establishment exchange failed"),
        b"echo:still-alive"
    );
}

#[tokio::test]
async fn missing_settings_times_out_and_closes_connection_with_h3_settings_error() {
    struct TimeoutObserver {
        observed: mpsc::UnboundedSender<ErrorKind>,
    }

    #[salvo_core::async_trait]
    impl Handler for TimeoutObserver {
        async fn handle(
            &self,
            req: &mut Request,
            _depot: &mut Depot,
            _res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            let err = req
                .web_transport_mut()
                .await
                .err()
                .expect("missing SETTINGS must time out");
            match err {
                salvo_core::Error::Io(io_err) => {
                    let _ = self.observed.send(io_err.kind());
                }
                other => panic!("expected Error::Io(TimedOut), got {other:?}"),
            }
        }
    }

    let (observed_tx, mut observed_rx) = mpsc::unbounded_channel();
    let (acceptor, address) = server_acceptor();
    let mut server = Server::new(acceptor);
    // Explicitly override the default 10s FuseConfig timeout via `quinn_mut()`.
    server
        .quinn_mut()
        .web_transport_handshake_timeout(Duration::from_millis(150));
    let handle = server.handle();
    let server_task = tokio::spawn(server.try_serve(Router::with_path("wt").goal(
        TimeoutObserver {
            observed: observed_tx,
        },
    )));

    let started = Instant::now();
    let close_reason = timeout(DEADLINE, async {
        let (_client, connection) = connect_client(address).await;
        let (mut connect_send, _connect_recv) = connection.open_bi().await.unwrap();
        connect_send
            .write_all(&encode_wt_connect_headers())
            .await
            .unwrap();
        // Never open a client control stream or send SETTINGS.
        connection.closed().await
    })
    .await
    .expect("connection did not close after missing SETTINGS");
    let elapsed = started.elapsed();

    assert_eq!(
        timeout(DEADLINE, observed_rx.recv()).await.unwrap(),
        Some(ErrorKind::TimedOut)
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "expected prompt timeout near 150ms, took {elapsed:?}"
    );
    match close_reason {
        quinn::ConnectionError::ApplicationClosed(close) => {
            assert_eq!(
                close.error_code.into_inner(),
                H3_SETTINGS_ERROR_CODE,
                "expected H3_SETTINGS_ERROR (0x0109), got {close:?}"
            );
        }
        other => panic!("expected ApplicationClosed(H3_SETTINGS_ERROR), got {other:?}"),
    }

    handle.stop_graceful(None);
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cancelled_web_transport_mut_closes_quic_connection_cleanly() {
    #[handler]
    async fn cancel_mid_accept(req: &mut Request) {
        // Cancel/drop `web_transport_mut()` after it has taken `PendingWebTransport`, well before
        // the server's handshake timeout fires.
        let timed = tokio::time::timeout(Duration::from_millis(60), req.web_transport_mut()).await;
        assert!(
            timed.is_err(),
            "accept should still be pending without SETTINGS"
        );
    }

    let (acceptor, address) = server_acceptor();
    let server = Server::new(acceptor).fuse_config(
        FuseConfig::default().with_web_transport_handshake_timeout(Duration::from_secs(5)),
    );
    let handle = server.handle();
    let server_task =
        tokio::spawn(server.try_serve(Router::with_path("wt").goal(cancel_mid_accept)));

    let started = Instant::now();
    let close_reason = timeout(DEADLINE, async {
        let (_client, connection) = connect_client(address).await;
        let (mut connect_send, _connect_recv) = connection.open_bi().await.unwrap();
        connect_send
            .write_all(&encode_wt_connect_headers())
            .await
            .unwrap();
        connection.closed().await
    })
    .await
    .expect("cancelled web_transport_mut left QUIC connection open");

    assert!(
        started.elapsed() < Duration::from_secs(2),
        "expected prompt teardown after handler cancelled accept"
    );
    match close_reason {
        quinn::ConnectionError::ApplicationClosed(close) => {
            assert_eq!(
                close.error_code.into_inner(),
                H3_REQUEST_CANCELLED_CODE,
                "expected H3_REQUEST_CANCELLED (0x010c), got {close:?}"
            );
        }
        other => panic!("expected ApplicationClosed(H3_REQUEST_CANCELLED), got {other:?}"),
    }

    handle.stop_graceful(None);
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn server_graceful_and_forceful_stop_terminate_stalled_webtransport_handshake() {
    #[derive(Clone)]
    struct StalledAccept {
        entered: Arc<Notify>,
    }

    #[salvo_core::async_trait]
    impl Handler for StalledAccept {
        async fn handle(
            &self,
            req: &mut Request,
            _depot: &mut Depot,
            _res: &mut Response,
            _ctrl: &mut FlowCtrl,
        ) {
            self.entered.notify_one();
            let _ = req.web_transport_mut().await;
        }
    }

    // 1) `stop_graceful(None)` terminates promptly once the connection's WebTransport handshake
    //    timeout elapses instead of hanging forever on a peer that never sends SETTINGS.
    {
        let entered = Arc::new(Notify::new());
        let (acceptor, address) = server_acceptor();
        let server = Server::new(acceptor).fuse_config(
            FuseConfig::default().with_web_transport_handshake_timeout(Duration::from_millis(180)),
        );
        let handle = server.handle();
        let server_task = tokio::spawn(server.try_serve(Router::with_path("wt").goal(
            StalledAccept {
                entered: entered.clone(),
            },
        )));

        let (_client, connection) = timeout(DEADLINE, connect_client(address)).await.unwrap();
        let (mut connect_send, _connect_recv) = timeout(DEADLINE, connection.open_bi())
            .await
            .unwrap()
            .unwrap();
        connect_send
            .write_all(&encode_wt_connect_headers())
            .await
            .unwrap();
        timeout(DEADLINE, entered.notified()).await.unwrap();

        handle.stop_graceful(None);
        timeout(Duration::from_secs(2), server_task)
            .await
            .expect("graceful stop hung on stalled WebTransport handshake")
            .unwrap()
            .unwrap();
        let close_reason = timeout(DEADLINE, connection.closed()).await.unwrap();
        assert!(
            matches!(
                close_reason,
                quinn::ConnectionError::ApplicationClosed(ref c)
                    if c.error_code.into_inner() == H3_SETTINGS_ERROR_CODE
            ),
            "expected H3_SETTINGS_ERROR, got {close_reason:?}"
        );
    }

    // 2) `stop_forceful()` terminates immediately and closes the QUIC connection even with a long
    //    handshake timeout.
    {
        let entered = Arc::new(Notify::new());
        let (acceptor, address) = server_acceptor();
        let server = Server::new(acceptor);
        let handle = server.handle();
        let server_task = tokio::spawn(server.try_serve(Router::with_path("wt").goal(
            StalledAccept {
                entered: entered.clone(),
            },
        )));

        let (_client, connection) = timeout(DEADLINE, connect_client(address)).await.unwrap();
        let (mut connect_send, _connect_recv) = timeout(DEADLINE, connection.open_bi())
            .await
            .unwrap()
            .unwrap();
        connect_send
            .write_all(&encode_wt_connect_headers())
            .await
            .unwrap();
        timeout(DEADLINE, entered.notified()).await.unwrap();

        let stop_started = Instant::now();
        handle.stop_forceful();
        timeout(Duration::from_secs(1), server_task)
            .await
            .expect("forceful stop did not immediately cancel stalled WebTransport handshake")
            .unwrap()
            .unwrap();
        let close_reason = timeout(Duration::from_secs(1), connection.closed())
            .await
            .expect("forceful stop did not close QUIC connection");
        assert!(stop_started.elapsed() < Duration::from_secs(1));
        assert!(
            matches!(
                close_reason,
                quinn::ConnectionError::ApplicationClosed(ref c)
                    if c.error_code.into_inner() == H3_REQUEST_CANCELLED_CODE
            ),
            "expected H3_REQUEST_CANCELLED on forceful drop, got {close_reason:?}"
        );
    }
}

#[tokio::test]
async fn ordinary_h3_get_request_succeeds_immediately_without_client_settings() {
    #[handler]
    async fn hello() -> &'static str {
        "hello"
    }

    let (acceptor, address) = server_acceptor();
    let server = Server::new(acceptor).fuse_config(
        FuseConfig::default().with_web_transport_handshake_timeout(Duration::from_secs(3)),
    );
    let handle = server.handle();
    let server_task = tokio::spawn(server.try_serve(Router::with_path("hello").get(hello)));

    let started = Instant::now();
    let response = timeout(DEADLINE, async {
        let (_client, connection) = connect_client(address).await;
        // Never open a client control stream or send SETTINGS.
        let (mut send, mut receive) = connection.open_bi().await.unwrap();
        send.write_all(&encode_get_headers("/hello")).await.unwrap();
        send.finish().unwrap();
        let body = receive.read_to_end(4096).await.unwrap();
        connection.close(0u32.into(), b"done");
        body
    })
    .await
    .expect("ordinary HTTP/3 GET request stalled without SETTINGS");

    assert!(
        started.elapsed() < Duration::from_secs(1),
        "ordinary HTTP/3 request must not wait for WebTransport handshake timeout"
    );
    assert!(
        response.ends_with(b"hello"),
        "expected response ending with 'hello', got {response:?}"
    );

    handle.stop_forceful();
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn rejected_webtransport_without_accept_reclaims_connection_for_sibling_requests() {
    #[handler]
    async fn reject_wt(res: &mut Response) {
        // Reject without calling `req.web_transport_mut()`.
        res.status_code(StatusCode::FORBIDDEN);
        res.render("forbidden");
    }

    #[handler]
    async fn hello() -> &'static str {
        "sibling-ok"
    }

    let (acceptor, address) = server_acceptor();
    let server = Server::new(acceptor);
    let handle = server.handle();
    let router = Router::new()
        .push(Router::with_path("wt").goal(reject_wt))
        .push(Router::with_path("hello").get(hello));
    let server_task = tokio::spawn(server.try_serve(router));

    let sibling_body = timeout(DEADLINE, async {
        let (_client, connection) = connect_client(address).await;
        let (mut wt_send, mut wt_recv) = connection.open_bi().await.unwrap();
        wt_send
            .write_all(&encode_wt_connect_headers())
            .await
            .unwrap();
        wt_send.finish().unwrap();
        let rejected = wt_recv.read_to_end(1024).await.unwrap();
        assert!(rejected.ends_with(b"forbidden"), "{rejected:?}");

        // The same QUIC / HTTP/3 connection must remain usable for subsequent requests.
        let (mut get_send, mut get_recv) = connection.open_bi().await.unwrap();
        get_send
            .write_all(&encode_get_headers("/hello"))
            .await
            .unwrap();
        get_send.finish().unwrap();
        let body = get_recv.read_to_end(1024).await.unwrap();
        connection.close(0u32.into(), b"done");
        body
    })
    .await
    .expect("rejected WebTransport CONNECT broke sibling HTTP/3 request");

    assert!(sibling_body.ends_with(b"sibling-ok"));

    handle.stop_forceful();
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn peer_settings_without_webtransport_closes_connection_with_h3_settings_error() {
    #[handler]
    async fn accept_wt(req: &mut Request) -> Result<(), salvo_core::Error> {
        let _ = req.web_transport_mut().await?;
        Ok(())
    }

    let (acceptor, address) = server_acceptor();
    let server = Server::new(acceptor);
    let handle = server.handle();
    let server_task = tokio::spawn(server.try_serve(Router::with_path("wt").goal(accept_wt)));

    let close_reason = timeout(DEADLINE, async {
        let (_client, connection) = connect_client(address).await;
        // Send empty SETTINGS (ENABLE_WEBTRANSPORT = 0) on the control stream.
        let mut control = connection.open_uni().await.unwrap();
        control.write_all(&[0, 4, 0]).await.unwrap();

        let (mut wt_send, _wt_recv) = connection.open_bi().await.unwrap();
        wt_send
            .write_all(&encode_wt_connect_headers())
            .await
            .unwrap();

        connection.closed().await
    })
    .await
    .expect("connection stayed open after invalid WebTransport SETTINGS");

    match close_reason {
        quinn::ConnectionError::ApplicationClosed(close) => {
            assert_eq!(
                close.error_code.into_inner(),
                H3_SETTINGS_ERROR_CODE,
                "expected H3_SETTINGS_ERROR (0x0109), got {close:?}"
            );
        }
        other => panic!("expected ApplicationClosed(H3_SETTINGS_ERROR), got {other:?}"),
    }

    handle.stop_graceful(None);
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
