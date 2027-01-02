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

# salvo-jwt-auth

JWT (JSON Web Token) authentication middleware for the Salvo web framework.

## Features

- **Flexible token extraction**: Extract tokens from headers, query parameters, cookies, or form data
- **Multiple authentication strategies**: Use either static keys or OpenID Connect for token validation
- **Easy integration**: Works seamlessly within Salvo's middleware system
- **Type-safe claims**: Decode tokens into your own custom claims structs
- **Configurable validation**: Customize token validation rules

## HTTP method selection

Token finders accept every HTTP method by default, including extension methods
such as `PROPFIND`. Use `.allowed_methods(vec![Method::GET])` to restrict a finder;
an explicit empty vector disables extraction for all methods.

The public `allowed_methods` field is now `Option<Vec<Method>>`: `None` means
unrestricted, and `Some(methods)` is an explicit allowlist. Wrap previous direct
vector assignments in `Some(...)`. The builder still accepts `Vec<Method>`.
Calling `allowed_methods_mut()` on an unrestricted finder first creates an
explicit list of standard methods, so edits and `clear()` keep their allowlist
semantics. Set the public field to `None` to restore unrestricted extraction.

## Installation

This is an official crate, so you can enable it in `Cargo.toml`:

```toml
salvo = { version = "*", features = ["jwt-auth"] }
```

Salvo uses `aws-lc-rs` as its default cryptography provider. To use the
RustCrypto provider for JWTs instead, disable Salvo's default features and
select `jwt-auth-ring`. The separate `ring` feature selects ring for Salvo's
rustls integration:

The JWT dependency is jsonwebtoken 12. Its RustCrypto backend uses the maintained
p256/p384 0.14 and rsa 0.10 families. Audit your application's final lockfile;
[the dependency security review](../../.github/DEPENDENCY_SECURITY.md) records
the resolved versions and remaining exceptions in other dependency paths.

```toml
salvo = { version = "*", default-features = false, features = [
    "server",
    "http1",
    "ring",
    "jwt-auth-ring",
] }
```

Enable only one of `jwt-auth` and `jwt-auth-ring` in normal builds. Cargo
features are additive, so an `--all-features` build or another dependency can
still enable both `jsonwebtoken` providers. In that case, install Salvo's
selected provider at the very start of the process, before any JWT operation.
This includes validation performed internally by `JwtAuth`, `ConstDecoder`, or
`OidcDecoder`, as well as direct `jsonwebtoken::encode` or
`jsonwebtoken::decode` calls:

```rust
fn main() {
    salvo::jwt_auth::install_crypto_provider()
        .expect("install the JWT crypto provider before first use");

    // Initialize the rest of the application here.
}
```

AWS-LC takes precedence when both Salvo JWT provider features are enabled. If
the application uses a custom process-wide `jsonwebtoken` provider, install
that provider itself instead of calling `install_crypto_provider`.

## Upgrading to jsonwebtoken 12

`ConstDecoder::from_secret` now returns `Result<ConstDecoder, JwtError>` and
rejects empty HMAC secrets. Handle the result with `?` during configuration, or
use `.expect("JWT secret must not be empty")` for a known nonempty constant.
The re-exported `DecodingKey::from_secret` and jsonwebtoken's
`EncodingKey::from_secret` are also fallible. Other constructors keep their
existing signatures. Direct jsonwebtoken users should upgrade their dependency
to version 12 so that key types and the process-wide crypto provider match.

## Quick Start

Use `HeaderFinder` for the standard `Authorization: Bearer <token>` header.
`force_passed(true)` lets the request reach your handler so the handler can
decide how to respond to authorized, unauthorized, and forbidden states.

```rust
use salvo::jwt_auth::{ConstDecoder, HeaderFinder, JwtAuthState, install_crypto_provider};
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

const SECRET: &[u8] = b"replace-with-a-secret-from-your-config";

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Claims {
    sub: String,
    exp: i64,
}

#[handler]
async fn me(depot: &mut Depot, res: &mut Response) {
    match depot.jwt_auth_state() {
        JwtAuthState::Authorized => {
            let data = depot.jwt_auth_data::<Claims>().unwrap();
            res.render(Json(&data.claims));
        }
        JwtAuthState::Unauthorized => res.render(StatusError::unauthorized()),
        JwtAuthState::Forbidden => res.render(StatusError::forbidden()),
    }
}

#[tokio::main]
async fn main() {
    install_crypto_provider()
        .expect("install the JWT crypto provider before first use");

    let auth = JwtAuth::<Claims, _>::new(ConstDecoder::from_secret(SECRET).expect("JWT secret must not be empty"))
        .finders(vec![Box::new(HeaderFinder::new())])
        .force_passed(true);

    let router = Router::new().hoop(auth).get(me);
    let acceptor = TcpListener::new("127.0.0.1:7878").bind().await;
    Server::new(acceptor).serve(router).await;
}
```

Avoid query-string tokens in production because URLs are commonly saved in
browser history, logs, and referrer headers. Prefer Authorization headers or
secure, `HttpOnly` cookies.

## Audience (`aud`) claim validation

`JwtAuth` supports the JWT `aud` claim through the decoder that you attach to
middleware. The middleware extracts the token and stores the decoded claims, but
claim validation is performed by the configured `JwtAuthDecoder`.

For static keys, use `ConstDecoder::with_validation` when your service needs to
accept tokens only for a specific audience. Configure `Validation` before
constructing the decoder:

```rust
use salvo::jwt_auth::{Algorithm, ConstDecoder, DecodingKey, Validation};

let mut validation = Validation::new(Algorithm::HS256);
validation.set_audience(&["api://salvo-service"]);
validation.required_spec_claims.insert("aud".to_owned());

let decoder = ConstDecoder::with_validation(
    DecodingKey::from_secret(SECRET).expect("JWT secret must not be empty"),
    validation,
);
```

For OpenID Connect, `OidcDecoder::new(issuer, audience)` is the shortest path.
It configures issuer validation and marks `aud` as required for the expected
audience:

```rust
use salvo::jwt_auth::OidcDecoder;

let decoder = OidcDecoder::new(
    "https://issuer.example.com",
    "api://salvo-service",
).await?;
```

If you need to accept more than one audience, build the OIDC decoder explicitly:

```rust
let decoder = OidcDecoder::builder("https://issuer.example.com")
    .audiences(["api://salvo-service", "api://salvo-admin"])
    .build()
    .await?;
```

By default, `OidcDecoder::new` and `OidcDecoder::builder` enforce `https://` and
reject non-global IP destinations (including loopback, RFC 1918 private ranges,
RFC 4193 unique-local IPv6, link-local / cloud metadata endpoints, and DNS
responses resolving to non-global addresses) on both discovery and JWKS fetches.
To connect to a trusted internal enterprise IdP on a private network (or when
supplying a custom `.http_client(...)`), opt out explicitly with
`.allow_non_global_ips(true)` (or `.reject_non_global_ips(false)`).

Passing `.validation(Validation::new(Algorithm::RS256))` also restricts accepted
JWK algorithms to RS256. A JWK may omit the optional `alg` field: the decoder then
uses only algorithms already allowed by the validation policy and compatible with
the key type and curve. A declared `alg` further restricts that policy. For
deployments with a known signing algorithm, configure it explicitly; symmetric
JWKs still require the explicit `allow_symmetric_jwks(true)` opt-in.

An unknown `kid` can trigger an early JWKS refresh for key rotation. Refreshes
are shared across decoder clones and have a one-second cooldown after completion,
including failures, so repeated cache misses do not cause one provider request
per token. A new key might require retrying after that cooldown.

### JWKS freshness and key removal

JWKS reuse has a bounded age. Initial age is the greater of apparent age from
`Date` and `Age` plus the monotonic time spent fetching the response (including
its body). Local residence then advances with `Instant`, so a wall-clock rollback
after receipt cannot extend reuse. A missing or invalid `Date` contributes zero;
a future `Date` never subtracts age. Every JWKS network refresh sends request
`Cache-Control: no-cache` to require intermediary validation.

A response is fresh only while `age < max-age`. After that, reuse is permitted
only inside `stale-while-revalidate`, or inside `stale-if-error` after a failed
refresh. The windows overlap; they are not added to each other. Without directives,
the defaults are one second fresh, one additional second for background refresh,
and 60 additional seconds on error: at most 61 seconds of reuse since origin
response age zero. Each duration is capped at 30 days, so even a very large IdP
value allows at most 60 days of reuse without a successful refresh. Provider
operators should send short explicit durations appropriate to their key-removal
requirements. Removing a key from the provider does not invalidate previously
cached copies immediately. These bounds apply to cache reuse under unchanged
provider data, not to a provider or intermediary that continues issuing apparently
new responses containing the removed key. JWT claim checks, including expiration,
still apply independently.

| Response directive | Decoder behavior |
| --- | --- |
| `max-age=0` | No fresh window; explicit stale allowances may still permit stale use. Omitted stale directives retain the defaults above. |
| `no-cache` | Validate over the network for each use, including a known `kid`; never fall back to an unvalidated cached key. |
| `no-store` | Validate for each use, use the response key only for that operation, and retain no JWKS or decoded key in the cache. |
| `must-revalidate` | Allow fresh reuse; disable all stale reuse, including on network failure. |

These restrictions win over duration directives regardless of field order and
apply on the next response even if the key bytes are unchanged. If an expired
cacheable response refreshes into `no-cache`/`no-store`, only the lookup that
performed that validation may use its transient key; later lookups must validate
again. Qualified
`no-cache` is handled conservatively as applying to the entire response. The
implementation does not use HTTP conditional requests or process `304` responses;
a successful full JWKS response is required.

The refresh budget is separate from freshness. The shared one-second cooldown
also applies to `no-cache`/`no-store`, including failures. A request during the
cooldown or another in-flight per-use validation fails closed; the decoder does
not reuse an unvalidated key to improve availability. If the provider explicitly
supports a network validation for every token, opt out of the cooldown after
construction:

```rust
let decoder = OidcDecoder::new(issuer, audience)
    .await?
    .revalidation_interval(std::time::Duration::ZERO);
```

One validation remains in flight at a time across clones. Changing this interval
does not extend the response's reuse window. A cancelled per-use validation
releases its refresh claim and starts the same cooldown.

Age and directive rules follow the conservative parts of
[RFC 9111](https://www.rfc-editor.org/rfc/rfc9111.html#section-4.2.3);
this is a JWKS cache, not a general-purpose HTTP cache.

Discovery metadata must include an `issuer` that exactly matches the configured
issuer URL, including any trailing slash. JWKS keys with an explicit `use` must
declare `sig`; explicit `key_ops` must include `verify` and contain only signature
operations. Keys without these optional fields remain supported. These checks
also apply when the provider rotates or refreshes its key set.

Troubleshooting audience failures:

- Make sure the token actually contains an `aud` claim. `OidcDecoder::new` and
  `.audiences(...)` require it automatically; for static keys, add `aud` to
  `required_spec_claims` if the claim must be present.
- Match the exact audience string issued by your identity provider, including
  prefixes such as `api://` when they are part of the configured audience.
- For OIDC tokens, pass the application/API audience, not the issuer URL. The
  issuer is validated separately from `aud`.
- If your identity provider issues multiple audiences, configure every accepted
  value with `audiences(...)` or use a custom decoder for more complex policy.
- If a token decodes without audience validation but fails after enabling it,
  inspect the provider's JWT template or API settings first; Salvo is comparing
  the decoded `aud` value against the validation configuration.

## Documentation & Resources

- [API Documentation](https://docs.rs/salvo-jwt-auth)
- [Example Projects](https://github.com/salvo-rs/salvo/tree/main/examples)

## ☕ Donate

Salvo is an open source project. If you want to support Salvo, you can ☕ [**buy me a coffee here**](https://ko-fi.com/chrislearn).

## ⚠️ License

Salvo is licensed under [Apache License, Version 2.0](LICENSE) ([http://www.apache.org/licenses/LICENSE-2.0](http://www.apache.org/licenses/LICENSE-2.0)).
