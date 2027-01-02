//! Salvo is a powerful web framework that can make your work easier.
//!
//! `salvo` uses a set of [feature flags] to reduce the amount of compiled and
//! optional dependencies.
//!
//! # Feature flags
//!
//! | Feature | Description | Default? |
//! | --- | --- | :---: |
//! | `cookie` | Support for Cookie | ✔️ |
//! | `preset` | Recommended batteries-included feature bundle (`aws-lc-rs`, `anyhow`, protocols, and middlewares) | ❌ |
//! | `server` | Built-in Server implementation | ✔️ |
//! | `server-handle` | Expose a [`ServerHandle`](salvo_core::server::ServerHandle) for graceful/forced shutdown | ✔️ |
//! | `http1` | Support for HTTP 1.1 protocol | ✔️ |
//! | `http2` | Support for HTTP 2 protocol | ✔️ |
//! | `routing-regex` | Regex paths and mixed segments such as `file-{id}.txt` | ✔️ |
//! | `catcher-html` | Built-in HTML error pages | ✔️ |
//! | `catcher-json` | Built-in JSON error responses | ✔️ |
//! | `catcher-xml` | Built-in XML error responses | ✔️ |
//! | `fs` | Filesystem serving (`NamedFile`) and MIME/charset detection | ✔️ |
//! | `multipart` | `multipart/*` form and file upload parsing | ✔️ |
//! | `http2-cleartext` | Support for HTTP 2 over cleartext TCP | ❌ |
//! | `quinn` | Use [quinn](https://crates.io/crates/quinn) to support HTTP 3 protocol | ❌ |
//! | `test` | Utilities for testing application | ❌ |
//! | `acme` | Automatically obtain certificates through ACME | ❌ |
//! | `rustls` | TLS built on [`rustls`](https://crates.io/crates/rustls) | ❌ |
//! | `openssl` | TLS built on [`openssl-tls`](https://crates.io/crates/openssl) | ❌ |
//! | `native-tls` | TLS built on [`native-tls`](https://crates.io/crates/native-tls) | ❌ |
//! | `tls12` | Allow TLS 1.2 (in addition to 1.3) for the rustls backend | ❌ |
//! | `aws-lc-rs` | Use [`aws-lc-rs`](https://crates.io/crates/aws-lc-rs) as the rustls crypto provider | ✔️ |
//! | `ring` | Use [`ring`](https://crates.io/crates/ring) as the rustls crypto provider | ❌ |
//! | `unix` | Listener based on Unix socket | ❌ |
//! | `socket2` | Tune listener socket options via [`socket2`](https://crates.io/crates/socket2) | ❌ |
//! | `fix-http1-request-uri` | Rewrite HTTP/1.1 absolute-form request URIs to origin-form | ✔️ |
//! | `matched-path` | Expose the matched route template on the request | ✔️ |
//! | `tower-compat` | Adapters for `tower::Layer` and `tower::Service` | ❌ |
//! | `anyhow` | Integrate with the [`anyhow`](https://crates.io/crates/anyhow) crate | ❌ |
//! | `eyre` | Integrate with the [`eyre`](https://crates.io/crates/eyre) crate | ❌ |
//! | `affix-state` | Middleware for adding shared application state to the request context | ❌ |
//! | `craft` | Generate handlers or endpoints with shared data | ❌ |
//! | `basic-auth` | Middleware for basic authentication | ❌ |
//! | `caching-headers` | Middleware for setting caching headers | ❌ |
//! | `catch-panic` | Middleware for catching panics | ❌ |
//! | `concurrency-limiter` | Middleware for limiting concurrency | ❌ |
//! | `force-https` | Middleware for forcing HTTPS | ❌ |
//! | `logging` | Middleware for logging requests and responses | ❌ |
//! | `request-id` | Middleware for setting a request ID | ❌ |
//! | `security-headers` | Middleware for browser security response headers | ❌ |
//! | `size-limiter` | Middleware for limiting request size | ❌ |
//! | `sse` | Server-Sent Events (SSE) middleware | ❌ |
//! | `timeout` | Middleware for setting a timeout | ❌ |
//! | `trailing-slash` | Middleware for handling trailing slashes | ❌ |
//! | `trusted-proxies` | Middleware for trusted reverse-proxy client IP and scheme resolution | ❌ |
//! | `websocket` | WebSocket implementation | ❌ |
//! | `cache` | Response caching middleware | ❌ |
//! | `compression` | Response compression middleware | ❌ |
//! | `cors` | CORS middleware | ❌ |
//! | `csrf` | CSRF protection middleware | ❌ |
//! | `flash` | Flash messages middleware | ❌ |
//! | `jwt-auth` | JWT authentication middleware using the AWS-LC provider | ❌ |
//! | `jwt-auth-ring` | JWT authentication middleware using the RustCrypto provider | ❌ |
//! | `oapi-repr` | Use numeric representations for OpenAPI enums with an integer repr | ❌ |
//! | `oapi` | OpenAPI 3 generation and Swagger/RapiDoc/ReDoc/Scalar UIs | ❌ |
//! | `otel` | OpenTelemetry integration | ❌ |
//! | `proxy` | Reverse-proxy middleware | ❌ |
//! | `rate-limiter` | Rate-limiting middleware | ❌ |
//! | `rfc9457` | RFC 9457 Problem Details responses | ❌ |
//! | `serve-static` | Static file / directory serving | ❌ |
//! | `session` | Cookie-based session middleware | ❌ |
//! | `tus` | [tus.io](https://tus.io) resumable upload protocol | ❌ |
//!
//! `jwt-auth` and `jwt-auth-ring` enable the same middleware with different
//! cryptography providers; `ring`-only builds (`default-features = false` with
//! `ring`) should select `jwt-auth-ring` instead of `jwt-auth`. Enable only one
//! in normal builds. If Cargo feature unification enables both, call
//! `jwt_auth::install_crypto_provider()` before any JWT operation.
//!
//! To build an HTTP/1-only server without compiling the `h2` dependency:
//!
//! ```toml
//! [dependencies]
//! salvo = { version = "2", default-features = false, features = ["server", "http1"] }
//! ```
//!
//! Add other features as needed. Cargo features are additive: `preset`, `http2`,
//! `http2-cleartext`, or dependencies that enable Hyper's HTTP/2 support (such as
//! `proxy`, `acme`, and the OIDC client in `jwt-auth`) will compile `h2` again.
//!
//! The minimal configuration above retains literal paths, whole-segment parameters,
//! `num`/`hex` constraints and whole-segment wildcards. Enable `routing-regex` for
//! regex patterns or mixed segments such as `file-{id}.txt`. Built-in errors use
//! plain text unless the corresponding `catcher-html`, `catcher-json` or
//! `catcher-xml` feature is enabled. Unsupported error formats fall back to HTML
//! when available, otherwise plain text. Custom response writers are unaffected.
#![doc(html_favicon_url = "https://salvo.rs/favicon-32x32.png")]
#![doc(html_logo_url = "https://salvo.rs/images/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub use salvo_core as core;
// #[doc(no_inline)]
pub use salvo_core::*;

// https://github.com/bkchr/proc-macro-crate/issues/10
extern crate self as salvo;

cfg_feature! {
    #![feature = "affix-state"]
    // #[doc(no_inline)]
    pub use salvo_extra::affix_state;
}
cfg_feature! {
    #![feature = "basic-auth"]
    // #[doc(no_inline)]
    pub use salvo_extra::basic_auth;
}
cfg_feature! {
    #![feature = "caching-headers"]
    // #[doc(no_inline)]
    pub use salvo_extra::caching_headers;
}
cfg_feature! {
    #![feature = "catch-panic"]
    // #[doc(no_inline)]
    pub use salvo_extra::catch_panic;
}
cfg_feature! {
    #![feature = "force-https"]
    // #[doc(no_inline)]
    pub use salvo_extra::force_https;
}
cfg_feature! {
    #![feature = "logging"]
    // #[doc(no_inline)]
    pub use salvo_extra::logging;
}
cfg_feature! {
    #![feature = "concurrency-limiter"]
    // #[doc(no_inline)]
    pub use salvo_extra::concurrency_limiter;
}
cfg_feature! {
    #![feature = "size-limiter"]
    // #[doc(no_inline)]
    pub use salvo_extra::size_limiter;
}
cfg_feature! {
    #![feature = "sse"]
    // #[doc(no_inline)]
    pub use salvo_extra::sse;
}
cfg_feature! {
    #![feature = "trailing-slash"]
    // #[doc(no_inline)]
    pub use salvo_extra::trailing_slash;
}
cfg_feature! {
    #![feature = "timeout"]
    // #[doc(no_inline)]
    pub use salvo_extra::timeout;
}
cfg_feature! {
    #![feature = "tower-compat"]
    pub use salvo_extra::tower_compat;
}
cfg_feature! {
    #![feature = "websocket"]
    // #[doc(no_inline)]
    pub use salvo_extra::websocket;
}
cfg_feature! {
    #![feature = "request-id"]
    // #[doc(no_inline)]
    pub use salvo_extra::request_id;
}
cfg_feature! {
    #![feature = "security-headers"]
    // #[doc(no_inline)]
    pub use salvo_extra::security_headers;
}
cfg_feature! {
    #![feature = "trusted-proxies"]
    // #[doc(no_inline)]
    pub use salvo_extra::trusted_proxies;
}
cfg_feature! {
    #![feature = "cache"]
    #[doc(no_inline)]
    pub use salvo_cache as cache;
}
cfg_feature! {
    #![feature = "_compression"]
    #[doc(no_inline)]
    pub use salvo_compression as compression;
}
cfg_feature! {
    #![feature = "cors"]
    #[doc(no_inline)]
    pub use salvo_cors as cors;
}
cfg_feature! {
    #![feature = "craft"]
    // #[doc(no_inline)]
    pub use salvo_craft as craft;
}
cfg_feature! {
    #![feature = "csrf"]
    #[doc(no_inline)]
    pub use salvo_csrf as csrf;
}
cfg_feature! {
    #![feature = "flash"]
    #[doc(no_inline)]
    pub use salvo_flash as flash;
}
cfg_feature! {
    #![feature = "_jwt-auth"]
    #[doc(no_inline)]
    pub use salvo_jwt_auth as jwt_auth;
}
cfg_feature! {
    #![feature = "proxy"]
    #[doc(no_inline)]
    pub use salvo_proxy as proxy;
}
cfg_feature! {
    #![feature = "rate-limiter"]
    #[doc(no_inline)]
    pub use salvo_rate_limiter as rate_limiter;
}
cfg_feature! {
    #![feature = "session"]
    #[doc(no_inline)]
    pub use salvo_session as session;
}
cfg_feature! {
    #![feature = "serve-static"]
    #[doc(no_inline)]
    pub use salvo_serve_static as serve_static;
}
cfg_feature! {
    #![feature = "otel"]
    #[doc(no_inline)]
    pub use salvo_otel as otel;
}
cfg_feature! {
    #![feature = "acme"]
    #[doc(no_inline)]
    pub use salvo_acme as acme;
}
cfg_feature! {
    #![feature = "oapi"]
    #[doc(no_inline)]
    pub use salvo_oapi as oapi;
}
cfg_feature! {
    #![feature = "tus"]
    #[doc(no_inline)]
    pub use salvo_tus as tus;
}

/// A list of things that automatically imports into application use salvo.
pub mod prelude {
    use salvo_core::cfg_feature;
    pub use salvo_core::prelude::*;

    cfg_feature! {
        #![feature = "affix-state"]
        pub use salvo_extra::affix_state;
    }
    cfg_feature! {
        #![feature = "basic-auth"]
        pub use salvo_extra::basic_auth::{BasicAuth, BasicAuthDepotExt, BasicAuthValidator};
    }
    cfg_feature! {
        #![feature = "caching-headers"]
        pub use salvo_extra::caching_headers::CachingHeaders;
    }
    cfg_feature! {
        #![feature = "catch-panic"]
        pub use salvo_extra::catch_panic::CatchPanic;
    }
    cfg_feature! {
        #![feature = "_compression"]
        pub use salvo_compression::{Compression, CompressionAlgo, CompressionLevel};
    }
    cfg_feature! {
        #![feature = "craft"]
        // #[doc(no_inline)]
        pub use salvo_craft::craft;
    }
    cfg_feature! {
        #![feature = "csrf"]
        pub use salvo_csrf::CsrfDepotExt;
    }
    cfg_feature! {
        #![feature = "force-https"]
        pub use salvo_extra::force_https::ForceHttps;
    }
    cfg_feature! {
        #![feature = "_jwt-auth"]
        pub use salvo_jwt_auth::{JwtAuthDepotExt, JwtAuth, JwtAuthState};
    }
    cfg_feature! {
        #![feature = "logging"]
        pub use salvo_extra::logging::Logger;
    }
    cfg_feature! {
        #![feature = "proxy"]
        pub use salvo_proxy::Proxy;
    }
    cfg_feature! {
        #![feature = "session"]
        pub use salvo_session::{SessionDepotExt, SessionHandler, SessionStore, SessionStoreAuth};
    }
    cfg_feature! {
        #![feature = "concurrency-limiter"]
        pub use salvo_extra::concurrency_limiter::max_concurrency;
    }
    cfg_feature! {
        #![feature = "size-limiter"]
        pub use salvo_extra::size_limiter::max_size;
    }
    cfg_feature! {
        #![feature = "sse"]
        pub use salvo_extra::sse::{SseEvent, SseKeepAlive};
    }
    cfg_feature! {
        #![feature = "trailing-slash"]
        pub use salvo_extra::trailing_slash::{self, TrailingSlash, TrailingSlashAction};
    }
    cfg_feature! {
        #![feature = "timeout"]
        pub use salvo_extra::timeout::Timeout;
    }
    cfg_feature! {
        #![feature = "tower-compat"]
        pub use salvo_extra::tower_compat::{TowerServiceCompat, TowerLayerCompat};
    }
    cfg_feature! {
        #![feature = "websocket"]
        pub use salvo_extra::websocket::WebSocketUpgrade;
    }
    cfg_feature! {
        #![feature = "request-id"]
        pub use salvo_extra::request_id::RequestId;
    }
    cfg_feature! {
        #![feature = "security-headers"]
        pub use salvo_extra::security_headers::SecurityHeaders;
    }
    cfg_feature! {
        #![feature = "trusted-proxies"]
        pub use salvo_extra::trusted_proxies::TrustedProxies;
    }
    cfg_feature! {
        #![feature = "serve-static"]
        pub use salvo_serve_static::{StaticFile, StaticDir, StaticResource, StaticResourceAuthorizer, SymlinkPolicy};
    }
    cfg_feature! {
        #![feature = "acme"]
        pub use salvo_acme::AcmeListener;
    }
    cfg_feature! {
        #![feature = "oapi"]
        pub use crate::oapi::{endpoint, RouterExt, EndpointArgRegister, EndpointOutRegister, OpenApi, ToParameter, ToParameters, ToSchema, ToResponse, ToResponses};
        pub use crate::oapi::swagger_ui::SwaggerUi;
        pub use crate::oapi::rapidoc::RapiDoc;
        pub use crate::oapi::redoc::ReDoc;
        pub use crate::oapi::scalar::Scalar;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hyper_handler_is_reexported() {
        fn assert_same_type<A, B>()
        where
            A: std::any::Any,
            B: std::any::Any,
        {
            assert_eq!(std::any::TypeId::of::<A>(), std::any::TypeId::of::<B>());
        }

        assert_same_type::<crate::HyperHandler, crate::conn::HyperHandler>();
        assert_same_type::<crate::HyperHandler, salvo_core::HyperHandler>();
        assert_same_type::<crate::PathSkipper, crate::prelude::PathSkipper>();
        assert_same_type::<crate::PathSkipper, salvo_core::handler::PathSkipper>();

        #[cfg(feature = "security-headers")]
        assert_same_type::<crate::security_headers::SecurityHeaders, crate::prelude::SecurityHeaders>(
        );

        #[cfg(feature = "trusted-proxies")]
        assert_same_type::<crate::trusted_proxies::TrustedProxies, crate::prelude::TrustedProxies>(
        );
    }
}
