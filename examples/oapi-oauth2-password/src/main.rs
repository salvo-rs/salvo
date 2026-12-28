use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::EncodingKey;
use salvo::jwt_auth::{ConstDecoder, HeaderFinder, install_crypto_provider};
use salvo::oapi::extract::{FormBody, JsonBody};
use salvo::oapi::security::{Flow, OAuth2, Password, Scopes, SecurityScheme};
use salvo::oapi::swagger_ui::oauth;
use salvo::oapi::{RouterExt as _, SecurityRequirement, ToSchema};
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

const SECRET_KEY: &[u8] = b"demo-oauth2-password-secret-key";
const SECURITY_SCHEME_NAME: &str = "oauth2_password";
const TOKEN_EXPIRES_IN_SECS: i64 = 3600;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct JwtClaims {
    sub: String,
    scopes: Vec<String>,
    exp: i64,
}

/// Form payload sent by Swagger UI's "Authorize" modal for the OAuth2 `password` flow.
#[derive(Debug, Deserialize, ToSchema)]
struct TokenRequest {
    #[serde(default)]
    grant_type: Option<String>,
    #[salvo(schema(example = "alice"))]
    username: String,
    #[salvo(schema(example = "secret"))]
    password: String,
    #[serde(default)]
    #[salvo(schema(example = "profile:read"))]
    scope: Option<String>,
}

/// OAuth2 token response returned to Swagger UI and API clients.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: i64,
    scope: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
struct UserProfile {
    username: String,
    scopes: Vec<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
struct AnnouncementInput {
    #[salvo(schema(example = "Maintenance window at 02:00 UTC"))]
    message: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
struct AnnouncementResult {
    published_by: String,
    message: String,
}

fn authenticate_demo_user(username: &str, password: &str) -> Option<&'static [&'static str]> {
    match (username, password) {
        ("alice", "secret") => Some(&["profile:read"]),
        ("admin", "admin123") => Some(&["profile:read", "admin:write"]),
        _ => None,
    }
}

/// Issue an OAuth2 bearer token using Resource Owner Password Credentials.
///
/// Demo accounts:
/// - `alice` / `secret` (`profile:read`)
/// - `admin` / `admin123` (`profile:read`, `admin:write`)
#[endpoint(tags("auth"), status_codes(200, 400, 401))]
async fn issue_token(form: FormBody<TokenRequest>) -> Result<Json<TokenResponse>, StatusError> {
    if let Some(grant_type) = form.grant_type.as_deref()
        && !grant_type.is_empty()
        && grant_type != "password"
    {
        return Err(StatusError::bad_request().brief("unsupported_grant_type"));
    }

    let Some(allowed_scopes) = authenticate_demo_user(&form.username, &form.password) else {
        return Err(StatusError::unauthorized().brief("invalid username or password"));
    };

    let requested_scopes: Vec<String> = form
        .scope
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();

    let granted_scopes: Vec<String> = if requested_scopes.is_empty() {
        allowed_scopes.iter().map(|s| (*s).to_owned()).collect()
    } else {
        for scope in &requested_scopes {
            if !allowed_scopes.contains(&scope.as_str()) {
                return Err(StatusError::bad_request().brief("invalid_scope"));
            }
        }
        requested_scopes
    };

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| StatusError::internal_server_error().brief("system clock error"))?
        .as_secs() as i64;
    let exp = now_secs + TOKEN_EXPIRES_IN_SECS;
    let claims = JwtClaims {
        sub: form.username.clone(),
        scopes: granted_scopes.clone(),
        exp,
    };
    let encoding_key = EncodingKey::from_secret(SECRET_KEY)
        .map_err(|_| StatusError::internal_server_error().brief("invalid signing key"))?;
    let access_token =
        jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &encoding_key)
            .map_err(|_| StatusError::internal_server_error().brief("failed to encode token"))?;

    Ok(Json(TokenResponse {
        access_token,
        token_type: "Bearer".to_owned(),
        expires_in: TOKEN_EXPIRES_IN_SECS,
        scope: granted_scopes.join(" "),
    }))
}

fn require_scope(depot: &Depot, required_scope: &str) -> Result<JwtClaims, StatusError> {
    let data = depot
        .jwt_auth_data::<JwtClaims>()
        .ok_or_else(StatusError::unauthorized)?;
    if !data.claims.scopes.iter().any(|s| s == required_scope) {
        return Err(StatusError::forbidden().brief("insufficient_scope"));
    }
    Ok(data.claims.clone())
}

/// Return the currently authenticated user's profile.
#[endpoint(tags("users"), status_codes(200, 401, 403))]
async fn current_user(depot: &mut Depot) -> Result<Json<UserProfile>, StatusError> {
    let claims = require_scope(depot, "profile:read")?;
    Ok(Json(UserProfile {
        username: claims.sub,
        scopes: claims.scopes,
    }))
}

/// Publish a system announcement (requires `admin:write` scope).
#[endpoint(
    tags("admin"),
    security(("oauth2_password" = ["admin:write"])),
    status_codes(200, 401, 403)
)]
async fn publish_announcement(
    body: JsonBody<AnnouncementInput>,
    depot: &mut Depot,
) -> Result<Json<AnnouncementResult>, StatusError> {
    let claims = require_scope(depot, "admin:write")?;
    Ok(Json(AnnouncementResult {
        published_by: claims.sub,
        message: body.message.clone(),
    }))
}

fn build_app() -> Router {
    let _ = install_crypto_provider();

    let jwt_auth: JwtAuth<JwtClaims, ConstDecoder> =
        JwtAuth::new(ConstDecoder::from_secret(SECRET_KEY).expect("demo secret must not be empty"))
            .finders(vec![Box::new(HeaderFinder::new())]);

    // Share authentication across /api, but document each route's scope separately.
    let protected_api = Router::with_path("api")
        .hoop(jwt_auth)
        .push(
            Router::with_path("me")
                .oapi_security(SecurityRequirement::new(
                    SECURITY_SCHEME_NAME,
                    ["profile:read"],
                ))
                .get(current_user),
        )
        .push(Router::with_path("announcements").post(publish_announcement));

    let api_router = Router::new()
        .push(Router::with_path("oauth/token").post(issue_token))
        .push(protected_api);

    let oauth2_scheme = SecurityScheme::OAuth2(OAuth2::with_description(
        [Flow::Password(Password::new(
            "/oauth/token",
            Scopes::from_iter([
                ("profile:read", "Read the authenticated user's profile"),
                ("admin:write", "Publish administrative announcements"),
            ]),
        ))],
        "OAuth2 Password Bearer flow (`alice` / `secret` or `admin` / `admin123`)",
    ));

    let doc = OpenApi::new("OAuth2 Password Bearer Demo API", "1.0.0")
        .add_security_scheme(SECURITY_SCHEME_NAME, oauth2_scheme)
        .merge_router(&api_router);

    let swagger_ui = SwaggerUi::new("/api-doc/openapi.json")
        .title("Salvo OAuth2 Password - Swagger UI")
        .oauth(
            oauth::Config::new()
                .client_id("salvo-swagger-demo")
                .app_name("Salvo OAuth2 Password Demo")
                .scopes(vec!["profile:read".to_owned()]),
        );

    api_router
        .unshift(doc.into_router("/api-doc/openapi.json"))
        .unshift(swagger_ui.into_router("/swagger-ui"))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    let router = build_app();
    println!("Swagger UI available at http://127.0.0.1:8698/swagger-ui/");
    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    Server::new(acceptor).serve(router).await;
}

#[cfg(test)]
mod tests {
    use salvo::test::{ResponseExt, TestClient};

    use super::*;

    #[tokio::test]
    async fn openapi_doc_exposes_oauth2_password_scheme_and_route_security() {
        let service = Service::new(build_app());
        let mut res = TestClient::get("http://localhost/api-doc/openapi.json")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));

        let doc: serde_json::Value = res.take_json().await.expect("valid OpenAPI JSON");
        let scheme = &doc["components"]["securitySchemes"][SECURITY_SCHEME_NAME];
        assert_eq!(scheme["type"], "oauth2");
        assert_eq!(scheme["flows"]["password"]["tokenUrl"], "/oauth/token");
        assert_eq!(
            scheme["flows"]["password"]["scopes"]["profile:read"],
            "Read the authenticated user's profile"
        );

        // Router-level `.oapi_security(...)` applies automatically to `/api/me`.
        assert_eq!(
            doc["paths"]["/api/me"]["get"]["security"],
            serde_json::json!([{ "oauth2_password": ["profile:read"] }])
        );

        // A second entry would let clients treat profile:read as an alternative.
        assert_eq!(
            doc["paths"]["/api/announcements"]["post"]["security"],
            serde_json::json!([{ "oauth2_password": ["admin:write"] }])
        );
    }

    #[tokio::test]
    async fn oauth2_password_token_flow_enforces_authentication_and_scopes() {
        let service = Service::new(build_app());

        // Unauthenticated call is rejected by `JwtAuth` middleware.
        let unauth = TestClient::get("http://localhost/api/me")
            .send(&service)
            .await;
        assert_eq!(unauth.status_code, Some(StatusCode::UNAUTHORIZED));

        // Obtain token as `alice` (`profile:read` only).
        let mut token_res = TestClient::post("http://localhost/oauth/token")
            .raw_form("grant_type=password&username=alice&password=secret&scope=profile%3Aread")
            .send(&service)
            .await;
        assert_eq!(token_res.status_code, Some(StatusCode::OK));
        let alice_token: TokenResponse = token_res.take_json().await.expect("token JSON");
        assert_eq!(alice_token.token_type, "Bearer");

        // `alice` can access `/api/me`.
        let mut me_res = TestClient::get("http://localhost/api/me")
            .add_header(
                "authorization",
                format!("Bearer {}", alice_token.access_token),
                true,
            )
            .send(&service)
            .await;
        assert_eq!(me_res.status_code, Some(StatusCode::OK));
        let profile: UserProfile = me_res.take_json().await.expect("profile JSON");
        assert_eq!(profile.username, "alice");

        // `alice` is forbidden from `/api/announcements` (`admin:write` required).
        let forbidden = TestClient::post("http://localhost/api/announcements")
            .add_header(
                "authorization",
                format!("Bearer {}", alice_token.access_token),
                true,
            )
            .json(&serde_json::json!({ "message": "hello" }))
            .send(&service)
            .await;
        assert_eq!(forbidden.status_code, Some(StatusCode::FORBIDDEN));

        // An admin-only token can publish without profile access.
        let mut admin_token_res = TestClient::post("http://localhost/oauth/token")
            .raw_form("grant_type=password&username=admin&password=admin123&scope=admin%3Awrite")
            .send(&service)
            .await;
        assert_eq!(admin_token_res.status_code, Some(StatusCode::OK));
        let admin_token: TokenResponse = admin_token_res.take_json().await.expect("token JSON");
        assert_eq!(admin_token.scope, "admin:write");
        let forbidden = TestClient::get("http://localhost/api/me")
            .add_header(
                "authorization",
                format!("Bearer {}", admin_token.access_token),
                true,
            )
            .send(&service)
            .await;
        assert_eq!(forbidden.status_code, Some(StatusCode::FORBIDDEN));

        let mut publish_res = TestClient::post("http://localhost/api/announcements")
            .add_header(
                "authorization",
                format!("Bearer {}", admin_token.access_token),
                true,
            )
            .json(&serde_json::json!({ "message": "Maintenance at 02:00 UTC" }))
            .send(&service)
            .await;
        assert_eq!(publish_res.status_code, Some(StatusCode::OK));
        let result: AnnouncementResult = publish_res.take_json().await.expect("announcement JSON");
        assert_eq!(result.published_by, "admin");
        assert_eq!(result.message, "Maintenance at 02:00 UTC");
    }
}
