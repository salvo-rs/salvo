use salvo::prelude::*;
use salvo::rate_limiter::{BasicQuota, FixedGuard, MokaStore, RateLimiter, RemoteIpIssuer};

#[handler]
async fn hello() -> &'static str {
    "Hello World"
}

#[handler]
async fn healthz() -> &'static str {
    "ok"
}

fn route() -> Router {
    // `RemoteIpIssuer` buckets global IPv6 clients by `/64` prefix by default, and
    // `PathSkipper` exempts `/healthz` using normalized segment-boundary matching
    // (immune to `/healthz/%2e%2e/` traversal or `/healthz-extra` prefix confusion).
    let limiter = RateLimiter::new(
        FixedGuard::new(),
        MokaStore::new(),
        RemoteIpIssuer,
        BasicQuota::per_second(1),
    )
    .skipper(PathSkipper::new().skip_exact("/healthz"));

    Router::with_hoop(limiter)
        .get(hello)
        .push(Router::with_path("healthz").get(healthz))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    Server::new(acceptor).serve(route()).await;
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use salvo::prelude::*;
    use salvo::test::TestClient;

    #[tokio::test]
    async fn path_skipper_exempts_healthz_without_bypassing_traversed_routes() {
        let service = Service::new(super::route());
        let peer_a: SocketAddr = "[2001:db8:abcd:1234::1]:51000".parse().unwrap();
        let peer_b: SocketAddr = "[2001:db8:abcd:1234::99]:51001".parse().unwrap();

        // Repeated `/healthz` probes bypass the rate limiter cleanly.
        for _ in 0..3 {
            let mut req = TestClient::get("http://localhost/healthz").build();
            *req.remote_addr_mut() = peer_a.into();
            let res = service.handle(req).await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
        }

        // First `/` request from `/64` subnet succeeds; second host in the same `/64`
        // shares the `/64` bucket, and `/healthz/%2e%2e/` does NOT bypass the limiter.
        let mut first = TestClient::get("http://localhost/").build();
        *first.remote_addr_mut() = peer_a.into();
        assert_eq!(
            service.handle(first).await.status_code,
            Some(StatusCode::OK)
        );

        let mut traversed = TestClient::get("http://localhost/healthz/%2e%2e/").build();
        *traversed.remote_addr_mut() = peer_b.into();
        assert_eq!(
            service.handle(traversed).await.status_code,
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
    }
}
