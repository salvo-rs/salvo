//! Session cookie names must retain their exact wire identity.
use salvo_core::http::header::{COOKIE, SET_COOKIE};
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_session::{
    ClientSessionCodec, CookieStore, ExpiredSessionStore, HandlerBuilder, MemoryStore,
    PrincipalSessionStore, SessionConflict, SessionDepotExt, SessionError, SessionHandler,
    SessionHandlerBuilder, SessionResult, SessionSnapshot, SessionStore, SignedCookieStore,
    StoreCapabilities,
};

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

#[test]
fn try_builder_and_reexports_are_ergonomic_and_non_panicking() {
    fn assert_reexports(
        _err: Option<SessionError>,
        _res: SessionResult<()>,
        _cap: StoreCapabilities,
        _conflict: SessionConflict,
        _codec: &impl ClientSessionCodec,
        _dyn_store: std::sync::Arc<dyn salvo_session::DynSessionStore>,
        _expired: &impl ExpiredSessionStore,
        _principal: &impl PrincipalSessionStore,
        _snapshot: Option<SessionSnapshot>,
    ) {
    }

    let signed = SignedCookieStore::new([11_u8; 32]).unwrap();
    let mem = MemoryStore::new();
    let dyn_store: std::sync::Arc<dyn salvo_session::DynSessionStore> =
        std::sync::Arc::new(mem.clone());
    assert_reexports(
        None,
        Ok(()),
        CookieStore::new().capabilities(),
        SessionConflict,
        &signed,
        dyn_store.clone(),
        &mem,
        &mem,
        None,
    );

    // `Arc<dyn DynSessionStore>` works directly with `SessionHandler::try_builder`.
    let _dyn_handler = SessionHandler::try_builder(dyn_store, &[42_u8; 64])
        .unwrap()
        .try_build()
        .unwrap();

    // Secrets shorter than 64 bytes fail cleanly without panicking.
    assert!(SessionHandler::try_builder(MemoryStore::new(), &[0_u8; 63]).is_err());
    assert!(SessionHandler::try_builder(MemoryStore::new(), &[]).is_err());

    let builder: SessionHandlerBuilder<MemoryStore> =
        SessionHandler::try_builder(MemoryStore::new(), &[42_u8; 64]).unwrap();
    let handler = builder.cookie_name("custom.sid").try_build().unwrap();
    assert!(format!("{handler:?}").contains("custom.sid"));

    // Invalid `__Host-` configuration fails in `try_build` as well.
    let invalid_host: SessionHandlerBuilder<MemoryStore> =
        SessionHandler::try_builder(MemoryStore::new(), &[42_u8; 64])
            .unwrap()
            .cookie_name("__Host-sid")
            .cookie_path("/sub");
    assert!(invalid_host.try_build().is_err());

    // Short (< 32-byte) SignedCookieStore keys fail cleanly.
    assert!(SessionHandler::signed_cookie([0_u8; 31]).is_err());
    assert!(HandlerBuilder::signed_cookie_with_name("app.sid", [0_u8; 16]).is_err());
}

#[tokio::test]
async fn signed_cookie_helpers_bind_cookie_name_context_and_track_renames() {
    let shared_key = [55_u8; 32];

    // `signed_cookie` followed by `.cookie_name(...)` must re-bind the store context to the
    // final cookie name so cookies cannot be replayed across endpoints sharing `shared_key`.
    let user_sessions = SessionHandler::signed_cookie(shared_key)
        .unwrap()
        .cookie_name("user.sid")
        .save_unchanged(false)
        .try_build()
        .unwrap();
    let admin_sessions = HandlerBuilder::signed_cookie_with_name("admin.sid", shared_key)
        .unwrap()
        .save_unchanged(false)
        .try_build()
        .unwrap();
    let default_sessions = SessionHandler::signed_cookie(shared_key)
        .unwrap()
        .save_unchanged(false)
        .try_build()
        .unwrap();

    let service = Service::new(
        Router::new()
            .push(
                Router::with_path("user")
                    .hoop(user_sessions)
                    .post(login)
                    .get(whoami),
            )
            .push(Router::with_path("admin").hoop(admin_sessions).get(whoami))
            .push(
                Router::with_path("default")
                    .hoop(default_sessions)
                    .get(whoami),
            ),
    );

    let login_res = TestClient::post("http://localhost/user?user=mallory")
        .send(&service)
        .await;
    let user_cookie = pair(&login_res);
    let raw_payload = user_cookie
        .strip_prefix("user.sid=")
        .expect("user.sid cookie");
    assert!(
        raw_payload.starts_with("s1."),
        "expected self-authenticated SignedCookieStore payload without double HMAC: {raw_payload}"
    );

    // Valid under `user.sid`.
    let mut user_me = TestClient::get("http://localhost/user")
        .add_header(COOKIE, &user_cookie, true)
        .send(&service)
        .await;
    assert_eq!(user_me.take_string().await.unwrap(), "mallory");

    // Rejected when transplanted to `admin.sid` or default `salvo.session.id`, even though all
    // three handlers share `shared_key`!
    let mut admin_me = TestClient::get("http://localhost/admin")
        .add_header(COOKIE, format!("admin.sid={raw_payload}"), true)
        .send(&service)
        .await;
    assert_eq!(admin_me.take_string().await.unwrap(), "");

    let mut default_me = TestClient::get("http://localhost/default")
        .add_header(COOKIE, format!("salvo.session.id={raw_payload}"), true)
        .send(&service)
        .await;
    assert_eq!(default_me.take_string().await.unwrap(), "");
}

#[cfg(feature = "encrypted-cookie")]
#[tokio::test]
async fn encrypted_cookie_helpers_encrypt_and_bind_cookie_name_context() {
    use salvo_session::EncryptedCookieStore;

    let shared_key = [88_u8; 32];
    let _direct = EncryptedCookieStore::new(shared_key).unwrap();

    assert!(SessionHandler::encrypted_cookie([0_u8; 31]).is_err());

    let user_sessions = SessionHandler::encrypted_cookie(shared_key)
        .unwrap()
        .cookie_name("enc.user.sid")
        .save_unchanged(false)
        .try_build()
        .unwrap();
    let admin_sessions = SessionHandler::encrypted_cookie_with_name("enc.admin.sid", shared_key)
        .unwrap()
        .save_unchanged(false)
        .try_build()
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

    let login_res = TestClient::post("http://localhost/user?user=secret-alice")
        .send(&service)
        .await;
    let user_cookie = pair(&login_res);
    let raw_payload = user_cookie
        .strip_prefix("enc.user.sid=")
        .expect("enc.user.sid cookie");
    assert!(raw_payload.starts_with("e1."));
    assert!(!raw_payload.contains("secret-alice"));

    let mut user_me = TestClient::get("http://localhost/user")
        .add_header(COOKIE, &user_cookie, true)
        .send(&service)
        .await;
    assert_eq!(user_me.take_string().await.unwrap(), "secret-alice");

    let mut admin_me = TestClient::get("http://localhost/admin")
        .add_header(COOKIE, format!("enc.admin.sid={raw_payload}"), true)
        .send(&service)
        .await;
    assert_eq!(admin_me.take_string().await.unwrap(), "");
}
