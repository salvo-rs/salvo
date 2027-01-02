use salvo::basic_auth::{BasicAuth, StaticBasicAuthValidator};
use salvo::prelude::*;

// Simple handler that returns "Hello" for authenticated requests
#[handler]
async fn hello() -> &'static str {
    "Hello"
}

// Create router with constant-time static basic authentication middleware
fn route() -> Router {
    let validator = StaticBasicAuthValidator::new("root", "pwd");
    let auth_handler = BasicAuth::new(validator);
    Router::with_hoop(auth_handler).goal(hello)
}

#[tokio::main]
async fn main() {
    // Initialize logging
    tracing_subscriber::fmt().init();

    // Bind server to port 8698 and start serving with strict ingress path/host checks
    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    Server::new(acceptor)
        .serve(Service::new(route()).strict())
        .await;
}

#[cfg(test)]
mod tests {
    use salvo::prelude::*;
    use salvo::test::{ResponseExt, TestClient};

    #[tokio::test]
    async fn test_basic_auth() {
        // Create a strict service instance from our router for testing purposes
        let service = Service::new(super::route()).strict();

        // Test case 1: Verify successful authentication with valid credentials
        let content = TestClient::get("http://0.0.0.0:8698/")
            .basic_auth("root", Some("pwd"))
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Hello"));

        // Test case 2: Verify authentication failure with invalid password
        let content = TestClient::get("http://0.0.0.0:8698/")
            .basic_auth("root", Some("pwd2"))
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert!(content.contains("Unauthorized"));

        // Test case 3: `Service::strict()` rejects encoded backslashes at ingress
        let rejected = TestClient::get("http://0.0.0.0:8698/%5cadmin")
            .basic_auth("root", Some("pwd"))
            .send(&service)
            .await;
        assert_eq!(rejected.status_code, Some(StatusCode::BAD_REQUEST));
    }
}
