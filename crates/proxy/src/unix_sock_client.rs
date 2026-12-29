use std::path::PathBuf;
use std::time::Duration;

use crate::{Client, HyperRequest, HyperResponse, Proxy, Upstreams};

use hyper::client::conn::http1::handshake;
use hyper::upgrade::OnUpgrade;
use salvo_core::http::{ReqBody, ResBody};
use salvo_core::rt::tokio::TokioIo;
use salvo_core::{BoxedError, Error};
use tokio::net::UnixStream;
use tokio::io::copy_bidirectional;
use tokio::time::timeout;

const UNIX_SOCKET_CONNECT_TIMEOUT: u64 = 5; // seconds
/// A client that creates a direct bidirectional channel (TCP tunnel) to a Unix socket.
///
/// This client is designed for scenarios where a raw data stream is established
/// between the client and the upstream service via a Unix socket. It works by
/// "hijacking" the client connection and forwarding all data at the transport layer.
#[derive(Default, Clone, Debug)]
pub struct UnixSockClient;

impl<U> Proxy<U, UnixSockClient>
where
    U: Upstreams,
    U::Error: Into<BoxedError>,
{
    /// Create a new `Proxy` that tunnels connections to a Unix socket.
    pub fn use_unix_sock_tunnel(upstreams: U) -> Self {
        Self::new(upstreams, UnixSockClient).response_timeout(Some(Duration::from_secs(30)))
    }
}

impl Client for UnixSockClient {
    type Error = Error;

    async fn execute(
        &self,
        proxied_request: HyperRequest,
        request_upgraded: Option<OnUpgrade>,
    ) -> Result<HyperResponse, Self::Error> {
        let trusted = proxied_request
            .extensions()
            .get::<crate::TrustedUnixSocketPath>();
        let (unix_sock_path, request_path) =
            crate::resolve_unix_target(proxied_request.uri(), trusted)?;
        execute_unix(
            proxied_request,
            request_upgraded,
            unix_sock_path.into(),
            request_path,
        )
        .await
    }
}

/// A Unix proxy client with an explicit socket path, independent of HTTP paths.
#[derive(Clone, Debug)]
pub struct ConfiguredUnixSockClient {
    socket_path: PathBuf,
}

impl UnixSockClient {
    /// Select a socket explicitly, including paths with arbitrary directory names.
    /// The upstream URI's path and query are then used only as the HTTP target.
    pub fn with_socket_path(path: impl Into<PathBuf>) -> ConfiguredUnixSockClient {
        ConfiguredUnixSockClient { socket_path: path.into() }
    }
}

impl Client for ConfiguredUnixSockClient {
    type Error = Error;
    async fn execute(&self, request: HyperRequest, upgraded: Option<OnUpgrade>) -> Result<HyperResponse, Self::Error> {
        let target = request.uri().path_and_query().map(|v| v.as_str()).unwrap_or("/").to_owned();
        execute_unix(request, upgraded, self.socket_path.clone(), target).await
    }
}

async fn execute_unix(
    proxied_request: HyperRequest,
    request_upgraded: Option<OnUpgrade>,
    socket_path: PathBuf,
    request_path: String,
) -> Result<HyperResponse, Error> {
        let request_upgrade = crate::get_upgrade_type(proxied_request.headers());
        let conn_ctrl = proxied_request.extensions().get::<salvo_core::conn::ConnCtrl>().cloned();
        let stream = timeout(
            Duration::from_secs(UNIX_SOCKET_CONNECT_TIMEOUT),
            UnixStream::connect(socket_path),
        )
        .await
        .map_err(|_| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Connection to unix socket timed out",
            ))
        })?
        .map_err(|e| Error::other(format!("Failed to connect to unix socket: {e}")))?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = handshake::<_, ReqBody>(io).await.map_err(Error::other)?;
        tokio::spawn(async move {
            if let Err(err) = conn.with_upgrades().await {
                tracing::error!(error = ?err, "Connection failed");
            }
        });
        let (mut parts, body) = proxied_request.into_parts();
        parts.uri = request_path.parse().map_err(Error::other)?;
        let final_request = HyperRequest::from_parts(parts, body);
        let mut response = sender
            .send_request(final_request)
            .await
            .map_err(Error::other)?;
        if response.status() == salvo_core::http::StatusCode::SWITCHING_PROTOCOLS {
            let selected = crate::get_upgrade_type(response.headers());
            if !crate::upgrade_types_match(request_upgrade.as_deref(), selected.as_deref()) {
                return Err(Error::other("upgrade type mismatch"));
            }
            let request_upgraded = request_upgraded.ok_or_else(|| Error::other("request does not have an upgrade extension"))?;
            let response_upgraded = hyper::upgrade::on(&mut response).await?;
            crate::spawn_upgrade(conn_ctrl, async move {
                match request_upgraded.await {
                    Ok(request_upgraded) => {
                        let mut incoming = TokioIo::new(request_upgraded);
                        let mut outgoing = TokioIo::new(response_upgraded);
                        if let Err(error) = copy_bidirectional(&mut incoming, &mut outgoing).await {
                            tracing::error!(?error, "Unix socket upgrade transfer failed");
                        }
                    }
                    Err(error) => tracing::debug!(?error, "Unix socket request upgrade failed"),
                }
            });
        }
        Ok(response.map(ResBody::from))
}

#[cfg(test)]
mod tests {
    use salvo_core::http::StatusCode;
    use salvo_core::prelude::*;
    use salvo_core::test::TestClient;

    use super::*;

    #[test]
    fn socket_suffix_is_a_complete_path_component() {
        let uri = "http://unix/run/app.sock.d/server.sock/api?q=1"
            .parse()
            .unwrap();
        assert_eq!(
            crate::extract_unix_paths_from_uri(&uri).unwrap(),
            ("/run/app.sock.d/server.sock".into(), "/api?q=1".into())
        );
    }

    #[test]
    fn test_proxy_creation() {
        let upstreams = vec!["http://unix:/var/run/my.sock"];
        let proxy = Proxy::new(upstreams, UnixSockClient);
        assert_eq!(proxy.upstreams().len(), 1);
    }

    #[tokio::test]
    async fn client_path_cannot_inject_unix_socket_path() {
        for (upstream, expected) in [
            ("", StatusCode::BAD_REQUEST),
            ("http://localhost", StatusCode::BAD_GATEWAY),
            ("http://unix/var/run", StatusCode::BAD_GATEWAY),
        ] {
            let router =
                Router::with_path("{**rest}").goal(Proxy::new(upstream, UnixSockClient));
            let res = TestClient::get("http://local.example/var/run/docker.sock/x")
                .send(router)
                .await;
            assert_eq!(res.status_code, Some(expected), "upstream={upstream:?}");
        }
    }
}
