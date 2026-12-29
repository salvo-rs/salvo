OpenAPI support for the Salvo web framework.

This crate provides automatic OpenAPI documentation generation using simple
procedural macros. Annotate your handlers and types, and get a complete OpenAPI
specification.

# Quick Start

1. Add the `oapi` feature to your Salvo dependency
2. Use `#[endpoint]` instead of `#[handler]` on your handlers
3. Derive `ToSchema` on your data types
4. Create an `OpenApi` instance and mount the Swagger UI

```ignore
use salvo::prelude::*;
use salvo::oapi::extract::*;

#[derive(ToSchema, serde::Deserialize)]
struct User {
    id: i64,
    name: String,
}

#[endpoint]
async fn get_user(id: PathParam<i64>) -> Json<User> {
    Json(User { id: *id, name: "Alice".into() })
}

#[tokio::main]
async fn main() {
    let router = Router::new()
        .push(Router::with_path("users/<id>").get(get_user));

    let doc = OpenApi::new("My API", "1.0.0").merge_router(&router);

    let router = router
        .push(doc.into_router("/api-doc/openapi.json"))
        .push(SwaggerUi::new("/api-doc/openapi.json").into_router("/swagger-ui"));

    let acceptor = TcpListener::new("127.0.0.1:8080").bind().await;
    Server::new(acceptor).serve(router).await;
}
```

# Key Traits

| Trait | Purpose | Derive Macro |
|-------|---------|--------------|
| [`ToSchema`] | Define JSON schema for types | `#[derive(ToSchema)]` |
| [`ToParameters`] | Define query/path parameters | `#[derive(ToParameters)]` |
| [`ToResponse`] | Define a single response type | `#[derive(ToResponse)]` |
| [`ToResponses`] | Define multiple response types | `#[derive(ToResponses)]` |

# Documentation UIs

Multiple OpenAPI documentation UIs are available:

| UI | Feature Flag | Description |
|----|--------------|-------------|
| Swagger UI | `swagger-ui` | Interactive API explorer |
| Scalar | `scalar` | Modern, beautiful API docs |
| RapiDoc | `rapidoc` | Customizable API documentation |
| ReDoc | `redoc` | Clean, responsive documentation |

# Authentication & Swagger UI (`OAuth2` / Bearer JWT)

Middleware authentication (such as `salvo::jwt_auth::JwtAuth`) and OpenAPI security metadata are
configured explicitly so your runtime protection and generated Swagger UI "Authorize" dialog stay
aligned:

1. **Register a security scheme** on [`OpenApi`] via [`OpenApi::add_security_scheme`] (for example,
   [`SecurityScheme::OAuth2`](security::SecurityScheme::OAuth2) with
   [`Flow::Password`](security::Flow::Password) or
   [`SecurityScheme::Http`](security::SecurityScheme::Http) Bearer JWT).
2. **Attach security requirements** either across an entire middleware-protected router subtree
   with [`RouterExt::oapi_security`] or on individual operations with
   `#[endpoint(security(("scheme_name" = ["scope"])))]`. OpenAPI treats separate
   security requirements as alternatives. When sibling routes require different scopes,
   put each requirement on its own route. An endpoint requirement is added to any
   inherited requirements.
3. **Configure Swagger UI OAuth defaults** (optional) with
   [`SwaggerUi::oauth`](swagger_ui::SwaggerUi::oauth).

```ignore
use salvo::oapi::security::{Flow, OAuth2, Password, Scopes, SecurityScheme};
use salvo::oapi::swagger_ui::oauth;
use salvo::oapi::{RouterExt as _, SecurityRequirement};
use salvo::prelude::*;

let protected_api = Router::with_path("api")
    .hoop(jwt_auth)
    .push(
        Router::with_path("me")
            .oapi_security(SecurityRequirement::new("oauth2_password", ["profile:read"]))
            .get(current_user),
    )
    // publish_announcement declares admin:write with #[endpoint(security(...))].
    .push(Router::with_path("announcements").post(publish_announcement));

let router = Router::new()
    .push(Router::with_path("oauth/token").post(issue_token))
    .push(protected_api);

let doc = OpenApi::new("My API", "1.0.0")
    .add_security_scheme(
        "oauth2_password",
        SecurityScheme::OAuth2(OAuth2::new([Flow::Password(Password::new(
            "/oauth/token",
            Scopes::from_iter([
                ("profile:read", "Read user profile"),
                ("admin:write", "Publish announcements"),
            ]),
        ))])),
    )
    .merge_router(&router);

let swagger = SwaggerUi::new("/api-doc/openapi.json")
    .oauth(oauth::Config::new().client_id("my-client"));
```

# Crate Features

- **`preset`** - Recommended batteries-included feature bundle (all UIs, YAML, `rfc9457`, `anyhow`, `jiff`, `uuid`, `ulid`, `url`, `decimal`, `smallvec`, `indexmap`, `compact_str`, `non-strict-integers`)

## Serialization

- **`yaml`** - Enable YAML serialization of OpenAPI objects

## Type Support

- **`chrono`** - Support for `chrono` date/time types (`DateTime`, `Date`, `NaiveDate`, `Duration`)
  - `DateTime` uses `format: date-time` per [RFC3339](https://xml2rfc.ietf.org/public/rfc/html/rfc3339.html#anchor14)
  - `Date` and `NaiveDate` use `format: date`

- **`time`** - Support for `time` crate types (`OffsetDateTime`, `PrimitiveDateTime`, `Date`, `Duration`)

- **`jiff`** - Support for `jiff` crate types (`Timestamp`, `ZonedDateTime`, `civil::Date`, `civil::Time`, `civil::DateTime`, `Span`, `SignedDuration`)

  - `civil::Time` and `civil::DateTime` serialize without a UTC offset and use plain string schemas.
    Use `Timestamp` for an instant with the OpenAPI `date-time` format.

- **`decimal`** - Support for `rust_decimal::Decimal` as String (default)

- **`decimal-float`** - Support for `rust_decimal::Decimal` as Number (mutually exclusive with `decimal`)

- **`uuid`** - Support for `uuid::Uuid` with `format: uuid`

- **`ulid`** - Support for `ulid::Ulid` with `format: ulid`

- **`url`** - Support for `url::Url` with `format: uri`

- **`smallvec`** - Support for smallvec 2 (`SmallVec<T, N>` is rendered as an array)

- **`indexmap`** - Support for `IndexMap` (rendered as object)

# Examples

Browse the [examples directory](https://github.com/salvo-rs/salvo/tree/master/examples)
for comprehensive examples including:

- `oapi-hello` - Basic OpenAPI setup
- `oapi-oauth2-password` - OAuth2 Password Bearer + `JwtAuth` middleware integrated with Swagger UI
- `oapi-todos` - CRUD API with documentation
- `oapi-upload` - File upload documentation

# Learn More

- [`derive@ToSchema`] - Schema derivation with all attributes
- [`derive@ToParameters`] - Parameter extraction documentation
- [`derive@ToResponse`] / [`derive@ToResponses`] - Response documentation
- [`macro@endpoint`] - Endpoint macro documentation
- [Security documentation][security] - API authentication setup

[security]: openapi/security/index.html
[to_schema_derive]: derive.ToSchema.html
