use jiff::{SignedDuration, Timestamp};
use jsonwebtoken::{self, EncodingKey};
use salvo::http::header::SET_COOKIE;
use salvo::http::{HeaderValue, Method, StatusError};
use salvo::jwt_auth::{ConstDecoder, CookieFinder, HeaderFinder};
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

// Demo-only key; in production load at least 32 cryptographically random bytes
// from a secret manager or environment variable instead of hardcoding.
const SECRET_KEY: &str = "demo-only-replace-with-32-byte-random-secret";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct JwtClaims {
    username: String,
    exp: i64,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    let auth_handler: JwtAuth<JwtClaims, _> = JwtAuth::new(
        ConstDecoder::from_secret(SECRET_KEY.as_bytes()).expect("JWT secret must not be empty"),
    )
    .finders(vec![
        Box::new(HeaderFinder::new()),
        Box::new(CookieFinder::new("jwt_token")),
    ])
    .force_passed(true);

    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    Server::new(acceptor)
        .serve(Router::with_hoop(auth_handler).goal(index))
        .await;
}
#[handler]
async fn index(req: &mut Request, depot: &mut Depot, res: &mut Response) -> anyhow::Result<()> {
    if req.method() == Method::POST {
        let (username, password) = (
            req.form::<String>("username").await.unwrap_or_default(),
            req.form::<String>("password").await.unwrap_or_default(),
        );
        if !validate(&username, &password) {
            res.render(Text::Html(LOGIN_HTML));
            return Ok(());
        }
        let exp = Timestamp::now() + SignedDuration::from_hours(14 * 24);
        let claim = JwtClaims {
            username,
            exp: exp.as_second(),
        };
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &claim,
            &EncodingKey::from_secret(SECRET_KEY.as_bytes())?,
        )?;
        // Store the JWT in an HttpOnly cookie (add `; Secure` when serving over HTTPS)
        // instead of a query parameter so tokens are not leaked via URLs, Referer headers,
        // or access logs.
        res.headers_mut().insert(
            SET_COOKIE,
            HeaderValue::from_str(&format!(
                "jwt_token={token}; HttpOnly; SameSite=Lax; Path=/"
            ))?,
        );
        res.render(Redirect::other("/"));
    } else {
        match depot.jwt_auth_state() {
            JwtAuthState::Authorized => {
                let data = depot.jwt_auth_data::<JwtClaims>().unwrap();
                res.render(Text::Plain(format!(
                    "Hi {}, you have logged in successfully!",
                    data.claims.username
                )));
            }
            JwtAuthState::Unauthorized => {
                res.render(Text::Html(LOGIN_HTML));
            }
            JwtAuthState::Forbidden => {
                res.render(StatusError::forbidden());
            }
        }
    }
    Ok(())
}

fn validate(username: &str, password: &str) -> bool {
    username == "root" && password == "pwd"
}

static LOGIN_HTML: &str = r#"<!DOCTYPE html>
<html>
    <head>
        <title>JWT Auth Demo</title>
    </head>
    <body>
        <h1>JWT Auth</h1>
        <form action="/" method="post">
        <label for="username"><b>Username</b></label>
        <input type="text" placeholder="Enter Username" name="username" required>

        <label for="password"><b>Password</b></label>
        <input type="password" placeholder="Enter Password" name="password" required>

        <button type="submit">Login</button>
    </form>
    </body>
</html>
"#;
