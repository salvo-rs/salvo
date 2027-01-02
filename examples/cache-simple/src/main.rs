use std::time::Duration;

use jiff::Timestamp;
use salvo::cache::{Cache, MokaStore, RequestIssuer};
use salvo::http::header::AUTHORIZATION;
use salvo::prelude::*;
use salvo::writing::Text;

// Handler for serving the home page with HTML content
#[handler]
async fn home() -> Text<&'static str> {
    Text::Html(HOME_HTML)
}

// Handler for short-lived cached response (5 seconds)
#[handler]
async fn short() -> String {
    format!("Hello World, my birth time is {}", Timestamp::now())
}

// Handler for long-lived cached response (1 minute)
#[handler]
async fn long() -> String {
    format!("Hello World, my birth time is {}", Timestamp::now())
}

// Map opaque credentials to a non-sensitive account identifier so raw bearer
// tokens are never echoed into response bodies or stored in cached payloads.
fn resolve_account_label(req: &Request) -> &'static str {
    match req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        Some("Bearer token-alice-secret") => "acct_alice",
        Some("Bearer token-bob-secret") => "acct_bob",
        Some(_) => "acct_guest",
        None => "anonymous",
    }
}

// Handler for user-scoped private cached response
#[handler]
async fn profile(req: &mut Request) -> String {
    let account_id = resolve_account_label(req);
    format!("Profile for {account_id} generated at {}", Timestamp::now())
}

fn route() -> Router {
    // Public cache bounded by total cached payload + header bytes (8 MiB) and 5s TTL
    let short_cache = Cache::new(
        MokaStore::builder()
            .max_byte_capacity(8 * 1024 * 1024)
            .time_to_live(Duration::from_secs(5))
            .build(),
        RequestIssuer::default(),
    );

    // Public cache bounded by 16 MiB and 60s TTL
    let long_cache = Cache::new(
        MokaStore::builder()
            .max_byte_capacity(16 * 1024 * 1024)
            .time_to_live(Duration::from_secs(60))
            .build(),
        RequestIssuer::default(),
    );

    // Fail-closed private cache isolated per `Authorization` header value
    let private_cache = Cache::new_private(
        MokaStore::with_max_byte_capacity(4 * 1024 * 1024),
        RequestIssuer::default().with_vary_header(AUTHORIZATION),
    );

    Router::new()
        .get(home)
        .push(Router::with_path("short").hoop(short_cache).get(short))
        .push(Router::with_path("long").hoop(long_cache).get(long))
        .push(Router::with_path("me").hoop(private_cache).get(profile))
}

#[tokio::main]
async fn main() {
    // Initialize logging system
    tracing_subscriber::fmt().init();

    // Bind server to port 8698 and start serving
    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    Server::new(acceptor).serve(route()).await;
}

// HTML template for the home page with links to cached endpoints
static HOME_HTML: &str = r#"
<!DOCTYPE html>
<html>
    <head>
        <title>Cache Example</title>
    </head>
    <body>
        <h2>Cache Example</h2>
        <p>
            This examples shows how to use cache middleware.
        </p>
        <p>
            <a href="/short" target="_blank">Cache 5 seconds</a>
        </p>
        <p>
            <a href="/long" target="_blank">Cache 1 minute</a>
        </p>
    </body>
</html>
"#;

#[cfg(test)]
mod tests {
    use salvo::test::{ResponseExt, TestClient};

    #[tokio::test]
    async fn private_cache_isolates_responses_per_authorization_header() {
        let service = salvo::Service::new(super::route());

        let alice_first = TestClient::get("http://localhost/me")
            .add_header("authorization", "Bearer token-alice-secret", true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        let bob = TestClient::get("http://localhost/me")
            .add_header("authorization", "Bearer token-bob-secret", true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        let alice_cached = TestClient::get("http://localhost/me")
            .add_header("authorization", "Bearer token-alice-secret", true)
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();

        assert_eq!(alice_first, alice_cached);
        assert!(alice_first.contains("acct_alice"));
        assert!(bob.contains("acct_bob"));
        assert!(!alice_first.contains("token-alice-secret"));
        assert!(!bob.contains("token-bob-secret"));
    }
}
