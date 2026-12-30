//! Real Unix socket upstreams support bidirectional upgrades and cancellation.
#![cfg(all(unix, feature = "unix-sock-client"))]
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use salvo_core::conn::{Acceptor, Listener};
use salvo_core::prelude::*;
use salvo_extra::websocket::WebSocketUpgrade;
use salvo_proxy::{Proxy, UnixSockClient};
use tokio_tungstenite::tungstenite::Message;

#[handler]
async fn websocket(req: &mut Request, res: &mut Response) -> Result<(), StatusError> {
    WebSocketUpgrade::new()
        .upgrade(req, res, |mut socket| async move {
            while let Some(Ok(message)) = socket.recv().await {
                if socket.send(message).await.is_err() {
                    break;
                }
            }
        })
        .await
}

#[tokio::test]
async fn unix_upgrade_transfers_both_ways_and_stops_with_its_front_server() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("app.sock.d");
    std::fs::create_dir(&path).unwrap();
    let path = path.join("server.sock");
    let upstream = Server::new(
        salvo_core::conn::UnixListener::new(path.clone())
            .bind()
            .await,
    );
    let upstream_handle = upstream.handle();
    let upstream = tokio::spawn(upstream.serve(Router::new().goal(websocket)));
    let front = TcpListener::new("127.0.0.1:0").bind().await;
    let address = front.holdings()[0].local_addr.clone().into_std().unwrap();
    let front = Server::new(front).max_connections(1);
    let handle = front.handle();
    let task = tokio::spawn(front.serve(Router::new().goal(Proxy::new(
        "http://unix/",
        UnixSockClient::with_socket_path(&path),
    ))));
    let stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut socket, response) =
        tokio_tungstenite::client_async(format!("ws://{address}/"), stream)
            .await
            .unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    socket
        .send(Message::Text("round trip".into()))
        .await
        .unwrap();
    let echoed = tokio::time::timeout(Duration::from_secs(3), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(echoed.into_text().unwrap(), "round trip");
    handle.stop_forceful();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(3), socket.next())
        .await
        .unwrap();
    assert!(ended.is_none_or(|frame| frame.is_err() || frame.is_ok_and(|frame| frame.is_close())));
    upstream_handle.stop_forceful();
    tokio::time::timeout(Duration::from_secs(3), upstream)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn unix_client_reuses_keep_alive_socket_across_http_requests() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use salvo_core::rt::tokio::TokioIo;
    use salvo_core::test::{ResponseExt, TestClient};

    let directory = tempfile::tempdir().unwrap();
    let sock_path = directory.path().join("pooled.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_clone = Arc::clone(&accepted);

    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let conn_id = accepted_clone.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| async move {
                        let body = format!("conn={conn_id}:{}", req.uri().path());
                        Ok::<_, Infallible>(hyper::Response::new(salvo_core::http::ResBody::from(
                            body,
                        )))
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let client = UnixSockClient::with_socket_path(&sock_path)
        .max_idle_per_socket(8)
        .idle_timeout(Duration::from_secs(30));
    let service =
        Service::new(Router::with_path("{**rest}").goal(Proxy::new("http://unix/", client)));

    for path in ["one", "two", "three"] {
        let mut res = TestClient::get(format!("http://localhost/{path}"))
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(res.take_string().await.unwrap(), format!("conn=1:/{path}"));
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    upstream_task.abort();
}

#[tokio::test]
async fn unix_client_pool_does_not_conflate_symlink_parent_dir_with_sibling_socket() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use salvo_core::rt::tokio::TokioIo;
    use salvo_core::test::{ResponseExt, TestClient};

    let directory = tempfile::tempdir().unwrap();
    let srv_dir = directory.path().join("srv");
    let other_dir = directory.path().join("other");
    let other_child = other_dir.join("child");
    std::fs::create_dir_all(&srv_dir).unwrap();
    std::fs::create_dir_all(&other_child).unwrap();

    // `srv/link -> ../other/child`, so `srv/link/../app.sock` resolves in the kernel
    // to `other/app.sock`, NOT `srv/app.sock`.
    let link_path = srv_dir.join("link");
    std::os::unix::fs::symlink(&other_child, &link_path).unwrap();

    let other_sock = other_dir.join("app.sock");
    let srv_sock = srv_dir.join("app.sock");
    let via_symlink_parent = link_path.join("..").join("app.sock");

    let spawn_backend = |sock: std::path::PathBuf, label: &'static str| {
        let listener = tokio::net::UnixListener::bind(sock).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_clone = Arc::clone(&accepted);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = accepted_clone.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| async move {
                            let body = format!("{label}:conn={conn_id}:{}", req.uri().path());
                            Ok::<_, Infallible>(hyper::Response::new(
                                salvo_core::http::ResBody::from(body),
                            ))
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        (accepted, handle)
    };

    let (other_accepted, other_task) = spawn_backend(other_sock, "other");
    let (srv_accepted, srv_task) = spawn_backend(srv_sock.clone(), "srv");

    // Both proxies deliberately share `UnixSockClient` (and its global `DEFAULT_UNIX_POOL`).
    let upstream_via_link = format!("http://unix{}", via_symlink_parent.to_str().unwrap());
    let upstream_direct_srv = format!("http://unix{}", srv_sock.to_str().unwrap());
    let svc_via_link = Service::new(
        Router::with_path("{**rest}").goal(Proxy::new(upstream_via_link, UnixSockClient)),
    );
    let svc_direct_srv = Service::new(
        Router::with_path("{**rest}").goal(Proxy::new(upstream_direct_srv, UnixSockClient)),
    );

    for step in ["first", "second"] {
        let mut r_other = TestClient::get(format!("http://localhost/{step}"))
            .send(&svc_via_link)
            .await;
        assert_eq!(r_other.status_code, Some(StatusCode::OK));
        assert_eq!(
            r_other.take_string().await.unwrap(),
            format!("other:conn=1:/{step}")
        );

        let mut r_srv = TestClient::get(format!("http://localhost/{step}"))
            .send(&svc_direct_srv)
            .await;
        assert_eq!(r_srv.status_code, Some(StatusCode::OK));
        assert_eq!(
            r_srv.take_string().await.unwrap(),
            format!("srv:conn=1:/{step}")
        );
    }

    assert_eq!(other_accepted.load(Ordering::SeqCst), 1);
    assert_eq!(srv_accepted.load(Ordering::SeqCst), 1);
    other_task.abort();
    srv_task.abort();
}
