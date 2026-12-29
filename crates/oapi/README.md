<div align="center">
<p><img alt="Salvo" width="132" style="max-width:40%;min-width:60px;" src="https://salvo.rs/images/logo-text.svg" /></p>
<p>
    <a href="https://github.com/salvo-rs/salvo/blob/main/README.md">English</a>&nbsp;&nbsp;
    <a href="https://github.com/salvo-rs/salvo/blob/main/README.zh.md">简体中文</a>&nbsp;&nbsp;
    <a href="https://github.com/salvo-rs/salvo/blob/main/README.zh-hant.md">繁體中文</a>
</p>
<p>
<a href="https://github.com/salvo-rs/salvo/actions">
    <img alt="build status" src="https://github.com/salvo-rs/salvo/workflows/ci-linux/badge.svg" />
</a>
<a href="https://github.com/salvo-rs/salvo/actions">
    <img alt="build status" src="https://github.com/salvo-rs/salvo/workflows/ci-macos/badge.svg" />
</a>
<a href="https://github.com/salvo-rs/salvo/actions">
    <img alt="build status" src="https://github.com/salvo-rs/salvo/workflows/ci-windows/badge.svg" />
</a>
<a href="https://codecov.io/gh/salvo-rs/salvo"><img alt="codecov" src="https://codecov.io/gh/salvo-rs/salvo/branch/main/graph/badge.svg" /></a>
<br>
<a href="https://crates.io/crates/salvo"><img alt="crates.io" src="https://img.shields.io/crates/v/salvo" /></a>
<a href="https://docs.rs/salvo"><img alt="Documentation" src="https://img.shields.io/docsrs/salvo.svg" /></a>
<a href="https://crates.io/crates/salvo"><img alt="Download" src="https://img.shields.io/crates/d/salvo.svg" /></a>
<a href="https://github.com/rust-secure-code/safety-dance/"><img alt="unsafe forbidden" src="https://img.shields.io/badge/unsafe-forbidden-success.svg" /></a>
<a href="https://github.com/rust-lang/rust/releases/tag/1.100.0"><img alt="Rust Version" src="https://img.shields.io/badge/rust-1.100%2B-blue" /></a>
<br>
<a href="https://salvo.rs">
    <img alt="Website" src="https://img.shields.io/badge/https-salvo.rs-%23f00" />
</a>
<a href="https://discord.gg/G8KfmS6ByH">
    <img src="https://img.shields.io/discord/1041442427006890014.svg?logo=discord">
</a>
<a href="https://gitcode.com/salvo-rs/salvo">
    <img src="https://gitcode.com/salvo-rs/salvo/star/badge.svg">
</a>
</p>
</div>

Salvo is an extremely simple and powerful Rust web backend framework. Only basic Rust knowledge is required to develop backend services.

# salvo-oapi

OpenAPI support for Salvo.

This is an official crate, so you can enable it in `Cargo.toml` like this:

```toml
salvo = { version = "*", features = ["oapi"] }
```

## Quick Start

Change `#[handler]` to `#[endpoint]`, build an `OpenApi` document from the
router, then mount the JSON document and a UI router.

```rust
use salvo::oapi::extract::QueryParam;
use salvo::prelude::*;

#[endpoint]
async fn hello(name: QueryParam<String, false>) -> String {
    format!("Hello, {}!", name.as_deref().unwrap_or("World"))
}

#[tokio::main]
async fn main() {
    let router = Router::new().push(Router::with_path("hello").get(hello));
    let doc = OpenApi::new("hello api", "0.1.0").merge_router(&router);

    let router = router
        .unshift(doc.into_router("/api-doc/openapi.json"))
        .unshift(SwaggerUi::new("/api-doc/openapi.json").into_router("/swagger-ui"));

    let acceptor = TcpListener::new("127.0.0.1:7878").bind().await;
    Server::new(acceptor).serve(router).await;
}
```

Open `http://127.0.0.1:7878/swagger-ui` to inspect the generated API document.

## Security scheme references

Security schemes in components accept inline objects and Reference Objects, including
references to another document. The builders preserve existing inline `SecurityScheme`,
`ApiKey`, `OAuth2`, and `OpenIdConnect` inputs and also accept `Ref` or
`RefOr<SecurityScheme>`:

```rust
use salvo_oapi::{Components, Ref, SecurityScheme};
use salvo_oapi::security::{Http, HttpAuthScheme};

let mut components = Components::new()
    .add_security_scheme("Bearer", SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)))
    .add_security_scheme("Shared", Ref::new("security.yaml#/components/securitySchemes/Bearer"));

components.security_schemes.insert(
    "Basic".into(),
    SecurityScheme::Http(Http::new(HttpAuthScheme::Basic)).into(),
);
```

`Components::security_schemes` now stores `RefOr<SecurityScheme>`. When migrating direct
map writes, add `.into()` to inline values as above. When reading entries, match
`RefOr::Type(scheme)` or `RefOr::Ref(reference)`. Custom wrapper types implementing
`Into<SecurityScheme>` should first convert to `SecurityScheme` before calling either
`add_security_scheme` or `extend_security_schemes`.

## Documentation & Resources

- [API Documentation](https://docs.rs/salvo-oapi)
- [Example Projects](https://github.com/salvo-rs/salvo/tree/main/examples)

## ☕ Donate

Salvo is an open source project. If you want to support Salvo, you can ☕ [**buy me a coffee here**](https://ko-fi.com/chrislearn).

## ⚠️ License

Salvo is licensed under [Apache License, Version 2.0](LICENSE) ([http://www.apache.org/licenses/LICENSE-2.0](http://www.apache.org/licenses/LICENSE-2.0)).

## Request body references

`Operation::request_body` accepts either an inline `RequestBody` or a `Ref`.
The public `Operation.request_body` field is `Option<RefOr<RequestBody>>`; direct
field assignments must wrap inline bodies with `.into()`, and readers should match
`RefOr::Type` or `RefOr::Ref`. Existing builder calls remain source compatible.
Inferred payload extractors preserve an explicit unresolved request-body reference.
