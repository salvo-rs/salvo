use std::fmt::Write;

use salvo::flash::{CookieStore, FlashDepotExt};
use salvo::http::cookie::Key;
use salvo::prelude::*;

#[handler]
pub async fn set_flash(depot: &mut Depot, res: &mut Response) {
    let flash = depot.outgoing_flash_mut();
    flash.info("Hey there!").debug("How is it going?");
    res.render(Redirect::other("/get"));
}

#[handler]
pub async fn get_flash(depot: &mut Depot, _res: &mut Response) -> String {
    let mut body = String::new();
    if let Some(flash) = depot.incoming_flash() {
        for message in flash.iter() {
            writeln!(body, "{} - {}", message.value, message.level).unwrap();
        }
    }
    body
}

fn route() -> Router {
    // Load a 64-byte master signing key from secret management in production.
    // Plain HTTP local dev uses `CookieStore::with_key(key)`; HTTPS production
    // deployments (including behind TLS-terminating proxies) should use
    // `CookieStore::host_prefixed(key)` for `__Host-` subdomain isolation.
    let key = Key::from(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
    Router::new()
        .hoop(CookieStore::with_key(key).into_handler())
        .push(Router::with_path("get").get(get_flash))
        .push(Router::with_path("set").get(set_flash))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    Server::new(acceptor).serve(route()).await;
}

#[cfg(test)]
mod tests {
    use salvo::http::header::{COOKIE, SET_COOKIE};
    use salvo::prelude::*;
    use salvo::test::{ResponseExt, TestClient};

    #[tokio::test]
    async fn signed_flash_cookie_round_trips_once() {
        let service = Service::new(super::route());
        let set_res = TestClient::get("http://localhost/set").send(&service).await;
        assert_eq!(set_res.status_code, Some(StatusCode::SEE_OTHER));
        let raw_cookie = set_res.headers()[SET_COOKIE].to_str().unwrap();
        let cookie_pair = raw_cookie.split(';').next().unwrap();

        let mut get_res = TestClient::get("http://localhost/get")
            .add_header(COOKIE, cookie_pair, true)
            .send(&service)
            .await;
        let body = get_res.take_string().await.unwrap();
        assert!(body.contains("Hey there! - info"));
    }
}
