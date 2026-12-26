//! Session cookie names must retain their exact wire identity.
use salvo_core::http::header::{COOKIE, SET_COOKIE};
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_session::{MemoryStore, SessionDepotExt, SessionHandler};

#[handler]
async fn login(req: &mut Request, depot: &mut Depot) {
    let user = req.query::<String>("user").unwrap();
    let session = depot.session_mut().unwrap();
    session.regenerate();
    session.insert("user", user).unwrap();
}

#[handler]
async fn whoami(depot: &mut Depot) -> String {
    depot
        .session()
        .unwrap()
        .get::<String>("user")
        .unwrap_or_default()
}

fn pair(response: &Response) -> String {
    response.headers()[SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn signed_session_tracks_cookie_header_edits_after_a_read() {
    #[handler]
    async fn edit(req: &mut Request) {
        if req.headers().contains_key("x-read-first") {
            let _ = req.cookies();
        }
        if let Some(replacement) = req.headers().get("x-replacement").cloned() {
            req.add_header(COOKIE, replacement, true).unwrap();
        } else {
            req.headers_mut().remove(COOKIE);
        }
    }

    let sessions = SessionHandler::builder(MemoryStore::new(), &[42; 64])
        .build()
        .unwrap();
    let service = Service::new(
        Router::new()
            .hoop(edit)
            .hoop(sessions)
            .post(login)
            .get(whoami),
    );
    let alice = pair(
        &TestClient::post("https://localhost/?user=alice")
            .send(&service)
            .await,
    );
    let bob = pair(
        &TestClient::post("https://localhost/?user=bob")
            .send(&service)
            .await,
    );
    for read_first in [false, true] {
        for (replacement, expected) in [(None, ""), (Some(bob.as_str()), "bob")] {
            let mut request =
                TestClient::get("https://localhost/").add_header(COOKIE, &alice, true);
            if read_first {
                request = request.add_header("x-read-first", "yes", true);
            }
            if let Some(value) = replacement {
                request = request.add_header("x-replacement", value, true);
            }
            let mut response = request.send(&service).await;
            assert_eq!(response.status_code, Some(StatusCode::OK));
            assert_eq!(
                response.take_string().await.unwrap(),
                expected,
                "read_first={read_first}"
            );
        }
    }
}

#[tokio::test]
async fn encoded_alias_cannot_select_another_valid_session() {
    let sessions = SessionHandler::builder(MemoryStore::new(), &[42; 64])
        .cookie_name("__Host-session")
        .secure_cookie(true)
        .build()
        .unwrap();
    let service = Service::new(
        Router::new()
            .hoop(sessions)
            .push(Router::with_path("login").post(login))
            .push(Router::with_path("me").get(whoami)),
    );
    let attacker = pair(
        &TestClient::post("https://app.example.test/login?user=attacker")
            .send(&service)
            .await,
    );
    let victim = pair(
        &TestClient::post("https://app.example.test/login?user=victim")
            .send(&service)
            .await,
    );
    let alias = attacker.replacen("__Host-session=", "%5F_Host-session=", 1);
    for (header, expected) in [
        (alias.clone(), ""),
        (format!("{victim}; {alias}"), "victim"),
    ] {
        let mut response = TestClient::get("https://app.example.test/me")
            .add_header(COOKIE, header, true)
            .send(&service)
            .await;
        assert_eq!(
            response.take_string().await.unwrap(),
            expected,
            "An encoded cookie name must not replace the authenticated cookie"
        );
    }
}

#[tokio::test]
async fn cross_cookie_name_substitution_with_shared_secret_is_rejected() {
    let store = MemoryStore::new();
    let shared_secret = &[77_u8; 64];
    let user_sessions = SessionHandler::builder(store.clone(), shared_secret)
        .cookie_name("user.session")
        .build()
        .unwrap();
    let admin_sessions = SessionHandler::builder(store, shared_secret)
        .cookie_name("admin.session")
        .build()
        .unwrap();

    let service = Service::new(
        Router::new()
            .push(
                Router::with_path("user")
                    .hoop(user_sessions)
                    .post(login)
                    .get(whoami),
            )
            .push(Router::with_path("admin").hoop(admin_sessions).get(whoami)),
    );

    let user_cookie = pair(
        &TestClient::post("http://localhost/user?user=mallory")
            .send(&service)
            .await,
    );
    let raw_signed_val = user_cookie
        .strip_prefix("user.session=")
        .expect("user.session cookie");

    // Replaying the valid signature from `user.session` under `admin.session` must fail MAC
    // verification.
    let transplanted = format!("admin.session={raw_signed_val}");
    let mut admin_res = TestClient::get("http://localhost/admin")
        .add_header(COOKIE, transplanted, true)
        .send(&service)
        .await;
    assert_eq!(admin_res.take_string().await.unwrap(), "");
}

#[tokio::test]
async fn without_signing_supports_self_authenticated_signed_cookie_store_without_double_mac() {
    let store = saysion::SignedCookieStore::new([99_u8; 32]).unwrap();
    let handler = SessionHandler::without_signing(store)
        .cookie_name("app.session")
        .save_unchanged(false)
        .build()
        .unwrap();

    let service = Service::new(
        Router::new()
            .hoop(handler)
            .push(Router::with_path("login").post(login))
            .push(Router::with_path("me").get(whoami)),
    );

    let login_res = TestClient::post("http://localhost/login?user=alice")
        .send(&service)
        .await;
    let cookie_pair = pair(&login_res);
    // SignedCookieStore payloads start directly with `s1.` rather than a 44-byte outer HMAC prefix.
    assert!(
        cookie_pair.starts_with("app.session=s1."),
        "unexpected double-signed cookie: {cookie_pair}"
    );

    let mut me_res = TestClient::get("http://localhost/me")
        .add_header(COOKIE, cookie_pair, true)
        .send(&service)
        .await;
    assert_eq!(me_res.take_string().await.unwrap(), "alice");
}
