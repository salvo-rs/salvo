# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Migration from rc.5

- `FormLimits` now caps non-file in-memory multipart text fields to `1 MiB` per
  field (`max_field_size`) and `2 MiB` combined across a request
  (`max_fields_size`), measured against both raw wire bytes and decoded UTF-8
  bytes. Disk-streamed file parts (`filename="..."`) remain governed by the
  request body size limit. Routes accepting larger text fields can raise these
  limits via `FormLimits::new().max_field_size(...).max_fields_size(...)` or
  `Request::set_form_limits`. (#2204)
- `WebSocketUpgrade` now defaults to `8 MiB` `max_message_size` (down from
  `64 MiB`), `2 MiB` `max_frame_size` (down from `16 MiB`), and `4 MiB`
  `max_write_buffer_size`. Applications exchanging larger WebSocket messages or
  frames can raise `max_message_size` and `max_frame_size` explicitly on
  `WebSocketUpgrade`. Browser-facing endpoints that authenticate via cookies
  should prefer `WebSocketUpgrade::browser_safe()`. (#2208, #2217)
- `RemoteIpIssuer` in `salvo-rate-limiter` now buckets global/unicast IPv6
  peers by their `/64` subnet prefix by default (and canonicalizes IPv4-mapped
  IPv6 addresses) so SLAAC address rotation within a `/64` cannot bypass quotas.
  Call `RemoteIpIssuer::per_host()` when `/128` per-address bucketing is
  required. (#2207, #2218)
- `salvo-oapi` documentation UIs (`Scalar`, `RapiDoc`, and `ReDoc`) now pin
  exact default CDN asset versions with SHA-384 `integrity` attributes and
  `crossorigin="anonymous"`, and `SwaggerUi` disables external online spec
  validation (`validatorUrl: null`) by default. Custom `lib_url` overrides omit
  the default SRI hash unless `integrity` is configured explicitly. (#2210)
- `Cache::new_private` in `salvo-cache` completely bypasses cache lookup,
  singleflight miss coalescing, and storage when paired with an unscoped
  `RequestIssuer`, and isolates stored entries in a private-scoped namespace
  (`CachedEntry::is_private_scoped`). Custom persistent `CacheStore`
  implementations supporting private caching should persist
  `CachedEntry::has_private_data()` and `CachedEntry::is_private_scoped()`
  alongside `outer_header_context()`. (#2214, #2218)

### Added

- Add `Service::strict()` preset (`reject_dot_segments(true)`,
  `reject_encoded_backslashes(true)`, and `enforce_sni_host_match(true)`),
  segment-boundary `PathSkipper`, and `#[salvo(extract(no_inherit))]` /
  `#[salvo(extract(flatten(no_inherit)))]` to isolate flattened `Extractible`
  sub-structs from parent `default_source(from = "body")` mass assignment.
  (#2215, #2216)
- Add `SecurityHeaders` middleware, `WebSocketUpgrade::browser_safe()`,
  `WebSocketUpgrade::require_same_origin()`, `WebSocketUpgrade::idle_timeout()`,
  and inbound/outbound WebSocket frame and message limit builders in
  `salvo_extra`. (#2208, #2212, #2217)
- Add `Cache::new_private`, `Cache::require_private_scope`, `Cache::max_body_bytes`,
  `MokaStore::with_max_byte_capacity`, `RequestIssuer::normalize_path`, and
  `RequestIssuer::with_vary_header` in `salvo-cache`, plus `SubnetIpIssuer` and
  `TrustedProxyIssuer::ipv6_prefix` in `salvo-rate-limiter`. (#2207, #2214, #2218)
- Add `OidcDecoderBuilder::reject_non_global_ips` (backed by an IANA
  special-purpose IPv4/IPv6 DNS-rebinding-safe connector) and `ConstDecoder`
  `with_audience` / `with_audiences` / `with_issuer` / `with_issuers` builders
  in `salvo-jwt-auth`. (#2213)
- Add `Tus::respect_forwarded_headers_with_hops`, `Tus::require_trusted_proxy_hops`,
  `Tus::download_idle_timeout`, `Tus::spawn_cleanup_task`, and
  `DiskStore::with_limits` in `salvo-tus`, `StaticDir::untrusted_files` in
  `salvo-serve-static`, and `CookieStore::with_key` / `CookieStore::host_prefixed`
  in `salvo-flash`. (#2208, #2211, #2214, #2219)

### Fixed

- Protect end-to-end and forwarding/auth headers from `Connection`-nominated
  removal while preserving original hop-by-hop nominations for trailer
  filtering in `salvo-proxy`. (#2203)
- Reject duplicate `Host` headers, invalid ports, and `Host` / `:authority`
  mismatches at ingress, fail closed (`400 Bad Request`) in `ForceHttps` when no
  unambiguous host is available, and populate `TlsInfo` across rustls, OpenSSL,
  native-tls, and Quinn listeners for `421 Misdirected Request` SNI checks.
  (#2205, #2215)
- Separate initial HTTP/1 request-header deadlines from idle keep-alive timeouts,
  wire HTTP/2 `TokioTimer` and stream bounds, enforce HTTP/3 initial header
  timeouts, and redact private key bytes in `Keycert` `Debug` output. (#2206)
- Synchronize `salvo-tus` `DiskStore` capacity-triggered expiration sweeps under
  per-upload locks, escape OpenAPI UI configuration strings against HTML/script
  breakout, enforce signed server-side expiry and final encoded byte-size checks
  on `salvo-flash` cookies, reclaim expired `salvo-rate-limiter` `MokaStore`
  buckets before evicting live entries, and bound default on-demand ACME
  in-memory certificate caches. (#2208, #2209, #2214)

## [2.0.0-rc.5] - 2026-12-31

- Update certon to 0.9.0, saysion to 0.8.1, multra to 3.2.0 and mime-infer to 6.0.2.
- Align OpenAPI extraction metadata, path templates and container ordering. (#2200)
- Add session builders, signed and encrypted cookies, proxy trailer forwarding and WebSocket heartbeats. (#2194, #2196, #2190)
- Fix WebTransport deadlines, HTTP/3 shutdown and cache handling of pre-populated responses. (#2198, #2195, #2197)

### Migration from rc.4

- Salvo and the examples now require Rust 1.100 or newer. (#2184)
- The OpenAPI `smallvec` feature now supports smallvec 2 only. Update direct
  dependencies to `smallvec = "2"` and replace `SmallVec<[T; N]>` with
  `SmallVec<T, N>`. The inline capacity does not limit the JSON array length.
- Inside a function annotated with `#[handler]` or `#[endpoint]`, use `Self`
  or a qualified path such as `self::list` to refer to the handler value.
  Use `Self::new()` for a generic handler. The bare name is now available
  for local bindings introduced by nested macros. Router registration such
  as `.get(list)` stays the same.

## [2.0.0-rc.4] - 2026-12-27

### Migration from rc.3

- Remove top-level arguments from `#[handler]` and `#[craft]`. These macros
  now report unexpected arguments at compile time. (#2162)
- CSRF and JWT form token finders skip multipart bodies by default. Call
  `allow_multipart(true)` on the finder to read tokens from uploads. Default
  JWT validation now checks the `nbf` claim when present. (#2169, #2140)
- Signed flash cookies now include their name in the signature. Older cookies
  without this binding are ignored. Session and flash cookies enforce cookie
  prefix requirements. (#2170, #2142)
- Update direct dependencies alongside Salvo. With `saysion` 0.8.0, propagate
  errors from `Session::prepare_delete()`. With `certon` 0.8.0, include a
  wildcard arm when matching `KeyType`. With `salvo-http3` 0.9.0, handle
  datagrams for other sessions via `ReadDatagramError::Other`.
- File handling now uses `mime-infer` 6.0.1 and multipart parsing uses
  `multra` 3.1.0. Repeated disposition parameters such as two `filename`
  values in one part are rejected.

### Added

- Inspect parsed route segments, capture decoded paths and check how the
  router was compiled. (#2110, #2111)
- Defer request ID response headers until after caching, configure the proxy
  response header timeout and observe WebTransport shutdown. (#2155, #2167, #2165)

### Fixed

- Discard untrusted forwarding headers, preserve upstream query parameters
  and use HTTP/1.1 pools for protocol upgrades. (#2133, #2141, #2164)
- Validate HTTP/3 content lengths and WebTransport targets, bound stream
  buffering and align the Host header with the request target. (#2127, #2166, #2171)
- Fix range handling for embedded assets and distinguish content encodings
  in file entity tags. (#2132, #2147)
- Correct sliding quota reset times and handle extreme quota periods.
  (#2156, #2120)

- `salvo-cache` now matches the full set of outer response headers before
  reusing a stored or coalesced response, including headers that a handler
  appends to. Persistent stores should discard older entries with incomplete
  header context.

## [2.0.0-rc.3] - 2026-12-18

### Migration from rc.2

- `salvo-rate-limiter` now uses `jiff` v1 (`jiff::SignedDuration` and
  `jiff::Timestamp`) instead of `time`.
- `salvo-acme` and `salvo-session` now depend on `certon` `0.7` and `saysion`
  `0.7` (both migrated from `time` to `jiff` v1, with `saysion`'s optional
  `redis` backend upgraded to `1.x`).
- Opinionated convenience feature bundles that exclude mutually exclusive
  backends or behavioral switches have been renamed from `full` to `preset` in
  `salvo`, `salvo_core`, `salvo-acme`, `salvo-jwt-auth`, `salvo-proxy`, and
  `salvo-oapi` (with the `salvo` facade alias renamed from `oapi-full` to
  `oapi-preset`, and `time` / `chrono` removed from `salvo-oapi`'s `preset` in
  favor of `jiff`). (#2100, #2101)

If your models still use `chrono` or `time`, enable the corresponding features
on the same version of `salvo-oapi` used by the facade. Cargo combines those
features with `oapi-preset`. Keep only the features your application needs.

```toml
[dependencies]
salvo = { version = "=2.0.0-rc.3", features = ["oapi-preset", "rate-limiter"] }
salvo-oapi = { version = "=2.0.0-rc.3", default-features = false, features = ["chrono", "time"] }
jiff = "1"
```

For a custom quota, replace `time::Duration::seconds(30)` with
`jiff::SignedDuration::from_secs(30)` in `BasicQuota::new` or `CelledQuota::new`.
You can also use `BasicQuota::set_seconds(100, 30)` without a direct Jiff
dependency. Existing calls to `per_second`, `per_minute` and `per_hour` still work.

If you persist quotas or fixed-window guards, test a saved record with your
serializer before upgrading. For incompatible records, decode them with the
old types and re-encode with the new types, preserving the period's subsecond
precision and the absolute reset instant. Version the records if old and new
workers share a store during rollout.

### Added

- Added an opt-in `jiff` feature to `salvo-oapi` and `salvo-oapi-macros` for
  OpenAPI schema generation of `jiff::Timestamp`, `jiff::ZonedDateTime`,
  `jiff::civil::Date`, `jiff::civil::Time`, `jiff::civil::DateTime`,
  `jiff::Span`, and `jiff::SignedDuration`. (#2100)

### Changed

- Migrated internal date/time handling in `salvo-rate-limiter`,
  `salvo-serve-static`, crate tests/doctests, and `examples` from `time` to
  minimal-feature `jiff` v1 (`default-features = false`). (#2100)
- Updated workspace dependencies (`certon` `0.7`, `saysion` `0.7`, `http` `1.6`,
  `bcrypt` `0.19.3`, `tracing-test` `0.2.6`, `xxhash-rust` `0.8.21`). (#2100)

## [2.0.0-rc.2] - 2026-12-14

### Changed

- Updated `saysion` and `certon` workspace requirements to `0.6.1` to align
  cryptography/randomness dependencies and pull in OCSP/AIA redirect hardening.
- Aligned `examples/Cargo.toml` `parking_lot` dependency to `0.13`. (#2098)

### Fixed

- Harden HTTP/3 graceful shutdown on idle connections, drain in-flight request
  tasks while releasing handlers on transport failure or disconnect, eliminate
  the `ConnectionGuard::drop` shutdown notification race, and enforce strict
  unsigned `u64` parsing/clamping in `HttpRange::parse`. (#2094)
- Harden `TrustedProxyIssuer` `X-Real-IP` fallback and IP canonicalization in
  `salvo-rate-limiter`, use `subtle::ConstantTimeEq` in `salvo-csrf`, fix
  RFC 7239 `Forwarded` parsing / upload host validation / Windows NTFS ADS
  sanitization in `salvo-tus`, and omit `Content-Length: 0` on bodyless
  requests in `salvo-proxy`. (#2095)
- Fix `salvo-oapi-macros` panics on shadowed std-container type aliases and
  incomplete `#[serde(content = "...")]` attributes, complete nested `$ref`
  rewriting with RFC 6901 pointer escaping in `salvo-oapi`, add
  `#[allow(non_camel_case_types)]` in `salvo-craft-macros`, and clean up
  workspace clippy warnings. (#2096, #2097)

## [2.0.0-rc.1] - 2026-12-12

### Migration from rc.0

- Replace deprecated Depot aliases such as `inject` and `obtain` with
  `insert_typed` and `get_typed`. Use `allowed_methods` and
  `allowed_methods_mut` on JWT finders.
- Implement atomic `verify_guard` in custom `RateStore` implementations.
  Custom tus stores must accept a locker in `delete_expired`.

### Changed

- OpenAPI derives path templates during route parsing and reports structured
  diagnostics when merging routers. Path builders can run reentrantly.
- ACME delegates renewals to certon and retries missing certificates.
  WebTransport keeps the connection and stream together during upgrades.
- Updated HTTP/3, multipart, MIME detection and session dependencies.

### Fixed

- Refresh cached request data after URI or header changes. Track body
  consumption directly and recheck size limits when reusing cached forms.
- Coordinate session persistence and cleanup when a session is replaced.

## [2.0.0-rc.0] - 2026-12-09

This first Salvo 2.0 release candidate requires Rust 1.95 or later.

### Migration from 1.x

- Enable the `test` feature explicitly for test helpers. Check optional
  filesystem, multipart, XML and middleware features when moving to 2.0.
- Update custom `Writer` implementations to the native async API. A hoop
  that sets a successful status short-circuits the remaining chain unless
  it explicitly delegates.
- Review the CSRF cookie and proxy path/host defaults, and update OpenAPI
  integrations that relied on inventory registration or a global schema namer.

### Added

- Compile supported routes into a radix trie and pre-flatten handler chains;
  routes with custom filters can still use the fallback matcher.

- Add opt-in `TcpListener::nodelay` and `TcpAcceptor::set_nodelay` to set
  `TCP_NODELAY` on accepted TCP connections, including those under TLS listeners.

### Changed

- Update to certon 0.5 and mime-infer 5. Custom ACME storage implementations
  must return and verify lock tokens. Public certificate timestamps now use
  `time::OffsetDateTime`. Extension-based responses now prefer the registered
  media types for Debian packages and Wavefront OBJ files.

## [1.3.0] - 2026-12-07

### Added

- Expose `Request::normalized_path()` and re-export `HyperHandler` for custom
  middleware and `Coupler` implementations.
- Add sharded, self-healing Tower layer compatibility with `compat_sharded`.
- Support optional per-response CSRF token masking and keyed `BcryptCipher`.
- Add `without_signing` session constructors for stores that already authenticate
  their payloads or use high-entropy server-side tokens.
- Support Subresource Integrity for Scalar, RapiDoc, and ReDoc assets, and add
  expiration sweeping for the TUS disk store.

### Changed

- Upgrade session support to saysion 0.5. Custom session stores use native async
  trait methods and structured `SessionError` values. Read-only session renewal
  uses `touch_session` to preserve concurrent data writes; malformed tokens and
  lifecycle conflicts use saysion's error predicates.
- Upgrade multipart parsing to multra 2.0 and enforce stage and part-count limits.
- Align `#[endpoint]` extraction, return types, and parameter destructuring with
  `#[handler]`; preserve handler identity and OpenAPI metadata through wrappers.
- Reduce routing allocations with inline path segments and unboxed built-in
  filters, deduplicate directory scans, and avoid copying OpenAPI response bodies.
- Parse `#[craft]` attributes with syn to preserve spans and remove regex usage.

### Fixed

- Fall back from HEAD to GET routes, guard dot segments, reap idle connection
  tasks, and preserve middleware short-circuiting on 400, 404, and 405 responses.
- Validate HTTP/1.1 transport schemes and request-target forms, handle complete
  HTTP/3 buffers, and correct WebSocket version and upgrade negotiation.
- Bound range parsing and cached body reads, validate JSON extraction shapes,
  and preserve body failures when extracting `Option<T>`.
- Harden OIDC refresh budgets, session cookie parsing and HMAC name binding,
  CSRF proof verification, and embedded SVG content disposition.
- Correct CORS preflight grants and cache variation, bound blocking compression
  tasks, skip compression for default SSE responses, and preserve flash on 3xx.
- Honor custom rustls providers, avoid unsupported native-tls HTTP/2 negotiation,
  harden ACME renewal, and fix proxy URL and status handling.
- Preserve OpenTelemetry propagator context and avoid counting rejected requests
  or clock jumps in rate guards; bound TUS metadata parsing and Moka store limits.
- Omit connection-specific headers on HTTP/2 and HTTP/3 timeouts and discard
  partially parsed cookies after errors.

## [1.2.2] - 2026-12-02

### Fixed

- Reject ambiguous path parameters during strict proxy forwarding. The built-in
  pooled proxy clients also reject NTLM and Negotiate credentials before forwarding.
- Preserve form parsing errors in `Request::try_form_or_query`. File and seekable
  responses handle modification times outside the HTTP date range without panicking.
- Skip the session cookie and store write for new, unchanged sessions when
  `save_unchanged(false)` is set. Existing sessions still renew their configured TTL.
- Honor `Accept` when serving directory listings, include `Vary: Accept`, and
  report directory read errors. Return HTTP 406 when no listing format is acceptable.
- Keep pending stream accepts alive in both WebTransport examples while handling
  other events, and continue serving the session after an empty stream.

## [1.2.1] - 2026-11-17

### Added

- Expose `PathParams::tail_segments()` and `tail_raw_segments()` so custom
  wildcard consumers can retain segment boundaries and original encoded spelling.

### Fixed

- Preserve encoded separators inside individual route parameters, including Matrix
  user IDs, and allow URL colons on Windows. Routing leaves the original request
  URI unchanged and rejects NUL, literal backslashes, and invalid UTF-8.
- Preserve wildcard segment boundaries for static resources and proxy forwarding.
  Static handlers reject embedded separators before resource lookup, and proxies
  re-encode each segment while retaining their default strict escape checks.
  Windows filesystem-name restrictions apply to static resources, not API routes.
- Publish versioned development dependencies before dependent crates so release
  packaging can resolve the synchronized workspace versions.

## [1.2.0] - 2026-11-17

### Added

- Make regex routing and built-in HTML, JSON, and XML error responses optional
  through `routing-regex`, `catcher-html`, `catcher-json`, and `catcher-xml`.
  All remain enabled by default and by `full`; minimal builds retain basic path
  routing and plain-text errors.
- Add router-owned extensions, one-shot `Response::after_response_hook` callbacks,
  and connection-control injection for OpenAPI endpoints.
- Expose complete TUS configuration through `Tus::with_options`, `options`, and
  `options_mut`, and complete ACME configuration through `AcmeListener::config`.
- Allow Unix socket proxy clients to configure the socket independently of the
  upstream HTTP path and query with `UnixSockClient::with_socket_path`.

### Changed

- Upgrade JWT support to jsonwebtoken 12 and patched RustCrypto dependencies.
  `ConstDecoder::from_secret`, the re-exported `DecodingKey::from_secret`, and
  jsonwebtoken's `EncodingKey::from_secret` now return `Result` and reject empty
  secrets. Handle these results when upgrading, and use jsonwebtoken 12 for
  direct dependencies so key and crypto-provider types match.
- Remove the unused `TusOptions::post_receive_interval` field.
  `lock_drain_timeout` now bounds upload lock acquisition and returns 503 on
  timeout; it does not shorten an acquired streaming download's lock lifetime.
- Bound automatic directory listings by scanned entries and encoded output
  bytes, returning 503 on overflow. Configure budgets with `listing_limits`.
- Extend runtime comparisons, multipart and streaming compression benchmarks,
  and downstream macro and schema contract validation.
- Patch example database dependencies for SQLite, RBatis caching, and PostgreSQL
  PEM parsing, and update dependency audit evidence and CI actions.

### Fixed

- Allow handler and endpoint names to coexist with parameter and local binding
  names, including zero-argument functions, raw identifiers, and extractor error
  bindings. Resolve generated dependency paths for renamed and direct crate use.
- Preserve conditional compilation, lint and deprecation attributes, borrowed
  lifetimes, and effective generic bounds in handler and extractor macros.
- Preserve service `Self`, `Arc<Self>`, explicit receiver lifetimes, method-level
  where clauses, and associated types and constants in crafted handlers and
  endpoint metadata, including stateless methods in generic impls.
- Match request extraction to directional serde renames, aliases, tuple field
  order, defaults, field sources, and optional flattened values. Try later
  sources when a body field is absent and propagate invalid header text.
- Decode documented delimited query and header arrays, including the default
  comma-separated `HeaderParam` encoding, honor explicit JSON parsers, and
  diagnose unsupported derived parameter encodings.
- Keep serialization-skipped request parameters available and conditionally
  serialized non-optional inputs required; preserve parameter options with
  `schema_with` and features on explicitly inline parameters.
- Match generated schemas to serde enum tags, adjacent unit variants,
  `rename_all_fields`, directional skips, transparent structs, container defaults,
  and conditional tuple positions. Honor nested public schema attributes on
  variants and fields, and avoid bounds on skipped or unused generic arguments.
- Compose actual generic schema types, including aliases and recursive types,
  without losing field annotations or requiring unrelated `ToSchema` bounds.
  Preserve object closure, property-count bounds, map key/value constraints,
  references, and parent properties across flattened and internally tagged schemas.
- Use `anyOf` for overlapping untagged and nullable alternatives; preserve fixed
  sequence lengths and heterogeneous tuple positions, serialized JSON map keys,
  arbitrary JSON values, zero bounds, and negative numeric constraints.
- Allocate valid, collision-resistant OpenAPI schema and response component names
  atomically, retain document model values, and disambiguate automatic operation IDs.
- Fix facade `request_body`, response `links`, and parameter `allow_reserved`
  expansions; accept URI string schema references and preserve inferred body
  schemas under description-only overrides. Require only `ToResponse` for
  reusable responses and reject unsupported multi-field response tuple derives.
- Resolve endpoint `Self` types and standard HTTP status constants, document
  wildcard path names and the catcher's `StatusError` body correctly, support
  unit output metadata, and retain every configured Swagger UI document.
- Honor explicit deprecation flags, array-level examples, empty example lists,
  named example precedence, and serialized schema titles.
- Anchor every regex route alternative while retaining verbose-mode comments,
  enforce exact character-class widths, and compare `HostFilter` names without
  case sensitivity.
- Close connections without a request during graceful shutdown while serving
  already-arrived HTTP/1 requests. Honor transport protocol selection and QUIC
  listener addresses, and record ACME TLS negotiation before protocol detection.
- Report and validate HTTP/3 request body lengths; preserve cached body bytes and
  framing when proxying inspected payloads and URL-encoded forms. Retain failures
  after failed or cancelled body reads instead of forwarding an empty body.
- Preserve raw request cookie names and serialize cookie changes once without
  overwriting unrelated response metadata. Apply HEAD and bodyless-status rules
  consistently, including HTTP/3, and negotiate supported catcher formats using
  Accept quality and exclusion rules.
- Preserve proxied percent-encoded paths, replace stale upstream representation
  metadata, validate WebSocket handshakes and Unix socket upgrade selections,
  and retain upgraded tunnels in the server connection lifecycle.
- Drop untrusted forwarded client IPs for non-IP peers, recognize IPv4-mapped
  trusted proxies, and isolate cache key components and conflicting authorities.
  Keep the default cache skipper limited to GET, including extension methods.
- Make CORS policies own their response grants, honor compression and static
  encoding exclusions, remove transformed representation digests, and stop static
  lookup at the first matching root. Preserve deferred compression errors.
- Honor JWKS revalidation and zero freshness, expose typed authentication errors,
  return 401 for failed JWT authentication, and skip blank tokens in finders.
- Omit query strings from OpenTelemetry spans by default; opt in to selected
  non-sensitive fields with `Tracing::query_fields`.
- Run middleware bcrypt CSRF operations on bounded blocking workers while
  retaining capacity until cancelled work finishes. Defer small-file preloading
  until conditional and range handling completes and buffer fragmented multipart
  file writes within a fixed budget.
- Serve only the committed TUS upload prefix and hold read locks through streamed
  downloads. Apply configured policies and normalized paths consistently, enforce
  upload ownership, and generate usable upload locations from trusted connection
  information.
- Apply ACME account, solver, storage, on-demand and renewal configuration, and
  tie certificate maintenance tasks to the listener lifecycle.

## [1.1.2] - 2026-11-10

### Added

- Add validated `__Host-` prefixed CSRF cookie storage.
- Expose response body production observations and optionally retain concurrency
  capacity until the response body finishes.
- Support references in OpenAPI operation request bodies.

### Fixed

- Reject ambiguous request paths before route authorization, including encoded
  separators and traversal forms.
- Keep upgraded connections within server lifecycle and capacity limits, and
  preserve admission progress when accepting connections is cancelled.
- Isolate generic extractor metadata by flattened child types and preserve user
  predicates when deriving `Extractible`.
- Keep OpenAPI header schema and content representations mutually exclusive.
- Serialize OpenAPI Link fields with standard names while accepting legacy aliases.
- Isolate origin-form response cache keys by validated Host authority, validate
  the outer response context before reusing cached headers, and honor request
  cache bypass directives.
- Honor an explicit preference for the identity encoding during compression
  negotiation.
- Enforce bounded OIDC JWKS freshness and cache validation directives.

### Changed

- Expand cancellation, fuzz, downstream macro, and OpenAPI contract regression
  coverage, and add Clippy correctness checks.
- Extend performance benchmarks for caching, static directory roots, streaming
  compression, rate guards, and runtime and feature costs.
- Keep performance comparisons working across local crate version bumps while
  preserving the external dependency lock.
- Pin CI actions and coverage tooling, retain failure diagnostics and dependency
  audit evidence, and bound cancellable workflow runs.
- Require matching package versions and successful quality checks at the exact
  tagged commit before publishing, and distinguish registry lookup errors from
  unpublished versions.

## [1.1.1] - 2026-11-06

### Fixed

- Upgrade session storage to saysion 0.4 so session regeneration revokes the
  previous server-side session ID. MemoryStore isolates stored data from request
  mutations and rejects stale saves after rotation or logout.
- Add HTTP regression coverage for login rotation, logout, metadata-only
  rotation, and concurrent requests attempting to restore revoked sessions.

### Changed

- Update certon to 0.4 and saysion to 0.4. Applications using saysion stores
  directly must use the same saysion version as salvo-session.

## [1.1.0] - 2026-11-02

### Added

- Run core routing and dispatch Criterion benchmarks in a dedicated workflow,
  retaining measurements, logs, and environment metadata for review.

- Expose client certificate chains, SNI and ALPN through `Request::tls_info` for
  Rustls and Rustls-backed HTTP/3 connections, with an mTLS authorization example.

### Changed

- **Breaking:** OpenAPI `Parameters.0` and its owned iterator now contain
  `RefOr<Parameter>` so path and operation parameter lists can retain references.
  Existing inline builders still accept `Parameter`; use `Parameters::from(vec)`
  instead of `Parameters(vec)` for a `Vec<Parameter>`, and match `RefOr` when
  reading the public list or use `iter_inline` to inspect inline entries.

- **Breaking:** JWT finders now use `Option<Vec<Method>>` for their public
  `allowed_methods` field: `None` accepts every method, including extensions;
  `Some(methods)` restricts extraction to that list. Wrap direct field assignments
  in `Some(...)`. The existing `allowed_methods(Vec<Method>)` builder still works,
  and an explicit empty list still disables token extraction. Mutable list access
  turns an unrestricted finder into an explicit list of standard methods.

- **Breaking:** tus `Metadata` values are now `Option<Vec<u8>>` instead of
  `Option<String>`. Use `Metadata::get_text` for strict UTF-8 access and convert
  text with `into_bytes` in custom stores and hooks. DiskStore reads previous
  string records but writes byte arrays, which older versions cannot read.

- Raise the minimum supported Rust version to 1.95 for Salvo and its examples.
- Check every root workspace target and feature in the Rust 1.95 MSRV CI job.

- Report dependency audit findings as CI warnings without blocking releases,
  while retaining audit output and the isolated default AWS-LC JWT consumer check.

- Import OpenAPI documents that omit the optional `paths` field, including
  documents containing only reusable components or incoming webhooks.

### Fixed

- Read and write OpenAPI references in path and operation parameter lists,
  preserving local and external references and their sibling metadata.

- Keep OpenAPI parameter `schema` and `content` mutually exclusive when merging
  documents or using parameter builders. Incoming content replaces the complete
  media-type map instead of accumulating multiple representations.

- Combine every OIDC JWKS Cache-Control field before parsing, so later cache
  directives such as `stale-if-error=0` also constrain cached key use.

- Stop sending HTTP/3 responses at the first header, data, trailer, or body
  error, reset the affected stream, and promptly release its response body.
  Preserve the connection when a rejected WebTransport CONNECT response fails.

- Generate buffered response ETags from the ordered response bytes, regardless of
  chunk boundaries, preventing incorrect `304 Not Modified` responses for distinct
  bodies. Single-buffer ETags and explicitly supplied response ETags are preserved.

- Parse `i128` and `u128` request parameters, including full-width values,
  lists and optional values, rather than returning an unsupported-type error.

- Group repeated request headers when deserializing a complete header struct,
  preserving ordered sequence values and first-value scalar behavior.

- Base HTTPS redirects and server request schemes on the listener's transport,
  preventing absolute-form URI spoofing and TLS redirect loops without URI fixing.

- Preserve response bytes and representation headers when a request or response
  carries `Cache-Control: no-transform`, including through compression-wrapped proxies.

- Audit dependencies before publishing any crate and document the unresolved
  RustCrypto JWT advisory in the dependency security policy.

- Cancel HTTP/3 request tasks when their connection closes or the server stops
  forcefully, while allowing accepted requests to finish on graceful shutdown.
- Cancel accepted connection tasks when the server's serving future is dropped,
  including pending handlers and idle keep-alive connections, while preserving
  graceful draining through `ServerHandle`.
- Resolve HTTP/3 request headers independently for peers that do not negotiate
  WebTransport, so incomplete headers do not block sibling HTTP requests.
  Preserve sequential acceptance for WebTransport's early stream handoff.

- Preserve outer request extensions across direct Tower service calls, including
  failures and cancellation.
- Keep static directory slash redirects on the same origin for paths beginning
  with multiple separators, including after filesystem path normalization.
- Require OIDC discovery metadata to contain the exact configured issuer, and
  exclude JWKs whose declared use or key operations do not permit verification.
- Parse OIDC JWKS cache directives with quoted-value boundaries and
  case-insensitive names, so extension arguments cannot extend key lifetimes.
- Make the default JWT header finder use the same methods and Authorization
  header as `HeaderFinder::new`, instead of silently rejecting every token.
- Use only `Authorization` for Basic authentication by default, keeping proxy
  credentials out of origin authentication. Applications that intentionally
  accept `Proxy-Authorization` can opt in with `BasicAuth::set_header_names`.
- Apply flash message minimum levels when reading incoming messages as well as
  saving outgoing messages, including when routes use different level policies.

- Exclude request query strings and client error URL contents from proxy failure
  logs while retaining the request method, path, and error type.
- Accept upstream protocol selections from multi-value `Upgrade` offers,
  including repeated header fields, while rejecting unoffered protocols or versions.
- Reject non-GET WebSocket handshakes before switching protocols, including when
  the upgrade handler is installed on a route that matches every method.

- Report RustSec `unsound` advisories as well as vulnerability advisories,
  with an offline regression for the advisory-only audit policy.

- Use the same explicit crypto provider for Rustls client certificate verification
  and server configuration, avoiding ambiguous provider selection with mTLS.
- Restore built-in ACME HTTP-01 and TLS-ALPN-01 challenge presentation, serve
  initial TLS validation on the bound listener, and cache newly issued certificates.
  Remove temporary challenges after issuance errors or cancellation. HTTP-01
  examples now start the challenge route before awaiting initial TLS binding.
- Reject `QueryString` in `ToParameters` derives instead of producing an invalid
  schema and extracting a named query parameter. Use `Query` for named values
  or construct a whole-query parameter with `content` manually.
- Preserve large floating-point OpenAPI constraints when their values fall
  outside the integer serialization range.
- Read back typeless OpenAPI schemas and preserve typed composition variants
  instead of rejecting generated documents or treating compositions as objects.
- Preserve JSON Schema constraints and other fields alongside `$ref` when
  reading OpenAPI schemas, instead of silently dropping reference siblings.
- Apply method-aware preconditions to ReadSeeker responses: ignore Range outside
  GET, ignore If-Modified-Since outside GET/HEAD, and return 412 for a matching
  If-None-Match on other methods.
- Bypass response caching and concurrent fill coalescing for conditional requests
  so origin handlers retain their precondition and conditional download behavior.
- Read all repeated `X-Forwarded-For` fields as one right-to-left chain in
  `TrustedProxyIssuer`, and stop at malformed hops so client-supplied prefixes
  cannot create fresh rate-limit identities behind a trusted proxy.
- Validate CSRF tokens for every unsafe HTTP method by default, including CONNECT
  and extension methods, while preserving explicit skipper overrides.
- Return HTTP 500 when saving a new or rotated CSRF token fails, instead of
  exposing an unsaved token and executing the application handler.
- Clean up interrupted multipart uploads and keep temporary files alive until
  the last `FilePart` clone is released.
- Retain temporary uploads in owned `FormFile` and `FormFiles` extractors until
  their last owner is dropped, so files remain readable after the request ends.
- Bound multipart parsing to 128 parts and 32 files by default, rejecting count
  overflows with HTTP 413 before creating additional temporary files. Configure
  larger or smaller route-specific limits with `FormLimits` middleware or
  `Request::set_form_limits`; byte limits continue to apply independently.
- Preserve multipart parsing failures in `FormFile` and `FormFiles` extractors,
  returning HTTP 413 for upload byte or count limits instead of HTTP 400.
- Roll back failed tus writes and discard uncommitted file tails before retrying.
- Accept case-insensitive tus upload media types and surrounding HTTP whitespace
  in creation-with-upload and PATCH requests.
- Preserve binary tus upload metadata and explicit empty values through parsing,
  storage reopening, and HEAD responses; ignore non-UTF-8 filename/filetype hints.
- Preserve byte ranges by skipping dynamic compression for partial responses.
- Inherit ancestor HTTP method constraints when generating OpenAPI operations,
  excluding routes whose method constraints conflict.
- Exclude pending cookie jar changes and partial responses from response caching,
  and bypass cached representations for range requests.
- Parse response cache directives as raw bytes with quoted-value boundaries,
  so opaque extensions cannot hide private/no-store/no-cache and quoted text
  cannot manufacture directives.
- Forward parameter names through optional extractors and reject missing required
  header, query and cookie values before constructing their wrappers.
- Decode escaped JSON object member names in derived request extractors while
  retaining borrowed values and support for field renames and aliases.

- Refresh query, payload, form and cookie caches after Tower request rewrites,
  while preserving consumed-body caches and application cookie edits during pass-through.
- Preserve bracketed query-list tokens around whitespace and opposite quote
  characters instead of rejecting numbers or silently corrupting string values.
- Read explicit empty bracketed query and header lists as empty typed collections, while
  preserving scalar strings and repeated-parameter values containing `[]`.
- Honor ETag precedence, lists and wildcards in conditional responses, while
  preserving write responses and non-200 statuses.
- Preserve response trailers during compression and offload compression flushing
  and finalization together with expensive writes.
- Compress boxed and channel response bodies with the same streaming negotiation,
  trailer forwarding, error handling and cancellation as other supported bodies.
- Cancel queued compression tasks when their response body is dropped instead of
  continuing work for disconnected clients.
- Compare wildcard and explicitly listed Accept-Encoding quality values when
  selecting compression with client preference enabled.
- Validate tus creation requests before allocating storage, remove uploads after
  creation-time stream failures, and pass final storage metadata to completion hooks.
- Omit unsupported TUS concatenation from advertised capabilities and reject
  partial or final creation requests even when a custom store declares it.
- Merge multipart form and file schemas instead of overwriting earlier endpoint
  parameters, preserving required fields and form constraints.
- Generate `Allow` for automatic 405 responses from complete built-in route matches,
  without replaying custom callbacks or overriding middleware response policies.
  When opaque filters prevent safely inferring any supported method, routing defaults
  to 404; service middleware can provide its own 405 status and `Allow` header.
- Honor TUS method overrides during endpoint selection, before access-control
  hoops and lifecycle hooks run, and reject malformed override headers.
- Reject malformed CSRF bcrypt proofs and costs that differ from the configured cost before
  verification, require bcrypt 0.19.2 or newer, and omit CSRF cipher keys from debug output.
- Reissue invalid session-backed CSRF proofs on safe requests after cipher key
  or token-size changes, instead of indefinitely reusing unusable tokens.
- Replace all depot JWT authentication results on each attempt so missing or
  rejected credentials cannot retain another middleware instance's claims/token,
  and successful authentication cannot retain an earlier error.

- Honor explicit OIDC JWT algorithm allowlists and share a one-second JWKS refresh cooldown
  across decoder clones, including failed refreshes and unknown key identifiers.
- Preserve consecutive path filters on the same router when generating OpenAPI paths.
- Honor `If-Range` validators in file responses, returning the full representation
  when a resumable download refers to a different version.
- Accept case-insensitive byte range units and ignore unknown range units in
  file, reader and embedded responses, while retaining byte-range error handling.
- Advertise the stored gzip coding of embedded `.svgz` and compressed X3D
  assets, including assets selected as directory defaults or fallbacks.
- Keep file content codings off generated precondition and range error pages,
  while preserving them for successful and not-modified file responses.

- Enforce strong `If-Match` preconditions for embedded assets before cache and range handling.
- Restore path cursors, captured parameters and matched path templates after failed
  composite filters, so alternative routes start from the original matching state.
  Routing tests also compile when `matched-path` is disabled.
- Omit query strings from core warnings about empty successful responses.
- Enable only the requested `salvo_extra` middleware features through `salvo`,
  avoiding unrelated WebSocket, Tower and request-ID dependencies for logging-only builds.
- Declare the Hyper dependency directly for standalone `tower-compat` builds.
- Recover request, depot and flow state when Tower layers short-circuit, fail or
  cancel their inner future, preserving HEAD handling and prepared response policy headers.
- Invoke tus upload completion hooks when PATCH finishes an upload, sharing
  response customization and error handling with creation-time completion.
- Preserve repeated response fields from tus completion hooks, including all
  `Set-Cookie` values, without overriding fields already set on the response.
- Apply TUS upload expiration only to unfinished resources, preserving completed
  uploads when their original upload timeout passes.
- Keep completed tus upload IDs reserved after payload renaming, preventing
  duplicate custom IDs from replacing existing upload metadata and download URLs.

- Preserve existing tus metadata if replacing its temporary file fails on Windows.
- Keep graceful server shutdown responsive to force-stop commands and release active
  connection accounting when a connection task panics or is cancelled.
- Enforce armed transport write-stall deadlines before accepting late scalar
  or vectored writes, while preserving relaxed upgraded connections.
- Complete the Tokio and futures `AsyncWrite` shutdown operations on channel-backed
  response bodies without requiring the sender to be dropped.
- Retain in-memory rate-limit guards until their reset time when idle expiration
  would otherwise discard an active quota. Capacity eviction and restarts remain
  best-effort limits of the in-memory store.
- Honor `Logger::log_status_error(false)` when recording response error details,
  and align `Logger::default()` with `Logger::new()`.
- Log finalized response statuses after Service media checks and catchers while retaining error diagnostics.
- Match `Accept-Encoding` content codings and the `q` parameter case-insensitively, so
  `gzip;Q=0` and `GZIP;q=0` reject gzip in compression and precompressed static file selection.
- Preserve leading spaces in Server-Sent Event data, event names, and IDs after
  standard EventSource parsing.

## [1.0.1] - 2026-10-05

### Fixed

- A QUIC connection was dropped when a joined listener, such as the TCP side of a combined
  HTTP/1.1, HTTP/2 and HTTP/3 server, accepted a connection during its handshake. A client that
  never finished its handshake also stalled all new QUIC connections for up to
  `tls_handshake_timeout`.
- Honor the `http1` and `http2` feature flags when enabling Hyper protocols. HTTP/1-only
  builds, including WebSocket support, no longer compile `h2` unless another dependency
  enables HTTP/2. Default protocol support is unchanged.
- Align the OpenTelemetry examples with the 0.33 dependencies used by `salvo-otel`.

## [1.0.0] - 2026-09-24

### Security

- Static file responses no longer serve XML-based documents inline, which allowed stored XSS
  when an application served attacker-supplied uploads. `image/svg+xml` and `text/xml` were
  classified as `inline` by their top-level `image`/`text` type, so an uploaded SVG carrying
  `<script>` — or an XML document naming an XSLT stylesheet through `<?xml-stylesheet ?>` —
  executed script in the serving origin when opened. XML-based content types now default to
  `attachment`, matching how `application/xml` and `application/xhtml+xml` already behaved.
  That covers the `+xml` suffix, an `xml` subtype, RFC 7303's `xml-dtd` and
  `xml-external-parsed-entity`, and the legacy `text/xsl` that `<?xml-stylesheet ?>` itself
  names. `text/html` still defaults to `inline`. Reported by sl91994.
- `NamedFile` and `StaticEmbed` responses now carry `X-Content-Type-Options: nosniff`.
- `salvo-otel` no longer records the full request URI. `Metrics` dropped `url.full` entirely,
  so query strings no longer become metric dimensions. `Tracing` replaced it with `url.path`
  plus a `url.query` whose `sig`, `Signature`, `AWSAccessKeyId` and `X-Goog-Signature` values
  are redacted, as the semantic conventions require.

### Added

- `NamedFileBuilder::use_content_type_options` and `NamedFile::use_content_type_options` to
  control the `X-Content-Type-Options` header.
- `StaticDir::disposition_type`, `StaticDir::use_content_type_options`,
  `StaticFile::disposition_type`, `StaticFile::attached_name` and
  `StaticFile::use_content_type_options`, so applications serving trusted assets can opt back
  into inline rendering, which previously had no public API on either handler.
- `NamedFileBuilder::disposition_name`, which sets the name `Content-Disposition` reports
  without forcing the disposition to `attachment` the way `attached_name` does.
- Cookie extractors now support structured JSON values. `CookieParam<T>` falls back to JSON when
  scalar conversion fails, while `#[derive(Extractible)]` accepts explicit cookie field sources
  such as `#[salvo(extract(source(from = "cookie", parse = "json")))]`.
- Changelog established for upcoming releases.
- Opt-in RFC 9457 Problem Details responses with typed extension members and OpenAPI integration
  via the `rfc9457` feature.
- Initial opt-in OpenAPI 3.2 document support in `salvo-oapi`, including the `$self` field.
- OpenAPI 3.2 object model in `salvo-oapi`:
  - Tag Object `summary`, `parent` and `kind`.
  - Server Object `name`.
  - Path Item Object `query` (via `PathItemType::Query`) and `additionalOperations`.
  - Parameter Object `in: querystring` (`ParameterIn::QueryString`) and `style: cookie`
    (`ParameterStyle::Cookie`).
  - Media Type Object `itemSchema`, `prefixEncoding` and `itemEncoding`.
  - Encoding Object nested `encoding`, `prefixEncoding` and `itemEncoding`.
  - Example Object `dataValue` and `serializedValue`.
  - Response Object `summary`, and `description` is now optional on input.
  - Components Object `mediaTypes`.
  - Discriminator Object `defaultMapping`.
  - XML Object `nodeType` (new `XmlNodeType` enum).
  - Security Scheme Object `deprecated` and `oauth2MetadataUrl`.
  - OAuth Flows Object `deviceAuthorization` (new `DeviceAuthorization` flow).
  - Info Object `summary`.
- Header Object gained the rest of its spec surface: `required`, `deprecated`, `style`,
  `explode`, `example`, `examples`, `content` and extensions, plus `Header::with_content`.
- Route discovery emits `QUERY` operations and custom HTTP methods (via
  `additionalOperations`) when the document declares OpenAPI 3.2. Documents that still declare
  3.1 skip such routes and log a warning explaining how to opt in.
- `#[endpoint]` parameters accept the `QueryString` location and the `Cookie` style.
- `Content::from_ref` / `Content::ref_location`, so a `content` map entry can reference a
  reusable Media Type Object without changing those maps to `RefOr<Content>`.
- `examples/oapi-3-2` demonstrates emitting a 3.2 document with a `QUERY` route.
- `salvo_core::fs::extension_content_encoding`, which reports the content coding a file
  extension implies, so a handler choosing a file to serve can tell that it already carries one.
- `salvo_core::conn::rustls::default_crypto_provider`, which reports the rustls `CryptoProvider`
  Salvo builds its TLS configurations with. Pass it to other rustls based libraries so the whole
  application agrees on one backend.
- `salvo-otel` records `http.server.active_requests`, `http.server.request.body.size` and
  `http.server.response.body.size`, which its documentation already described. The in-flight
  gauge is decremented from a drop guard, so a cancelled request — a client disconnect or a
  timeout — does not leave it drifting upwards.
- `Metrics::with_known_methods` and `Tracing::with_known_methods` widen the set of request
  methods reported verbatim in `http.request.method`, for applications serving methods beyond
  RFC 9110 and RFC 5789 (WebDAV's `PROPFIND`, say).
- `salvo-otel` gained a `matched-path` feature, on by default, which supplies `http.route`.
  Through the `salvo` crate it follows that crate's own `matched-path` feature.

### Changed

- **Breaking.** Several public enums and structs gained variants or fields, which can break
  downstream exhaustive matches and struct literals even though the wire format change is
  purely additive:
  - `PathItemType::Query`, `ParameterIn::QueryString`, `ParameterStyle::Cookie` and
    `Flow::DeviceAuthorization` are new variants.
  - `SecurityScheme::MutualTls` gained a `deprecated` field.
  - `Header::schema` is now `Option<RefOr<Schema>>` so a header can describe its value with
    `content` instead. `Header::default()` still yields a `String` schema, so serialized output
    is unchanged.
- `OpenApi` still defaults to emitting OpenAPI 3.1; 3.2 remains opt-in via
  `OpenApi::openapi_version`.
- **Breaking.** `salvo-otel`'s `Metrics` middleware now emits the instruments the
  OpenTelemetry HTTP semantic conventions define, replacing names it had invented. Dashboards
  and alerts built on the old names have to be repointed:
  - `salvo_request_duration_ms` became `http.server.request.duration`, and it measures
    **seconds** rather than milliseconds, with the bucket boundaries the conventions
    recommend. A Prometheus exporter renders it as `http_server_request_duration_seconds`.
  - `salvo_request_count` and `salvo_error_count` are gone. The conventions define no such
    instruments: the duration histogram already carries the request count
    (`http_server_request_duration_seconds_count`), and failures are selected by filtering on
    `error.type` or `http.response.status_code`.
  - The instruments are registered under the `salvo-otel` instrumentation scope, versioned
    and carrying the semantic conventions' schema URL, instead of a bare `salvo` meter.
- **Breaking.** `salvo-otel`'s metric dimensions changed to the ones the conventions list, so
  the number of time series is now proportional to the number of routes instead of growing
  with traffic:
  - `url.full` — one series per distinct URI, query string included — was replaced by
    `http.route`, the matched route template (`/users/{id}`). A request that matched no route
    carries no `http.route` at all rather than a fallback, and a goal mounted at the router
    root is reported as `/`.
  - `exception.message` was replaced by `error.type`, which carries the status code of a
    server error. The old attribute was unbounded, and it was appended to the labels of
    `salvo_request_count` and `salvo_request_duration_ms` but not of `salvo_error_count`, so
    a failed request produced a different label set than a successful one on the same metric.
  - A request method outside RFC 9110 and RFC 5789 is now reported as `_OTHER`, so a client
    cannot open a time series per made-up method name. See `Metrics::with_known_methods`.
  - `url.scheme` and `network.protocol.version` were added. A request target given in absolute
    form lets the client choose the scheme, so a scheme other than `http` or `https` is
    reported as `_OTHER` for the same reason an unknown method is; spans still record it.
- **Breaking.** `salvo-otel`'s `Tracing` middleware follows the same conventions:
  - Spans are named `{method} {route}` — `GET /users/{id}` — instead of `{method} {uri}`,
    which made every distinct URI its own span name.
  - `url.full` gave way to `url.path`, a redacted `url.query` and `url.scheme`, and
    `http.route` was added.
  - `network.protocol.version` reports `1.1` and `2` rather than the `HTTP/1.1` form
    `Version`'s `Debug` output produces.
  - An unknown request method is reported as `_OTHER`, with the value the client sent kept in
    `http.request.method_original`.
  - A `5xx` response now sets `error.type` and an error span status. A `4xx` does not: it is a
    valid outcome for a server span.
  - `http.response.header.content-length`, which was not an attribute the conventions define,
    became `http.response.body.size`, and it is left out for a response whose body the
    catcher fills in after middleware returns rather than reported as zero.
  - `client.address` reports the peer's IP (`198.51.100.4`) with the port split out into
    `client.port`, instead of salvo's `socket://198.51.100.4:54321` display form.
  - The `telemetry.sdk.name`, `telemetry.sdk.version` and `telemetry.sdk.language` attributes
    were removed from every span. They describe the resource, and the SDK already reports them
    there.
- **Behavior change.** Serving an SVG or XML file through `StaticDir`, `StaticFile` or
  `NamedFile` now sends `Content-Disposition: attachment` by default, so following a link to
  one downloads it instead of rendering it, and `<object>`/`<embed>`/`<iframe>` no longer
  display it. Referencing the same file from `<img>`, CSS `url()` or `<use>` is unaffected,
  because browsers ignore `Content-Disposition` on subresource loads. Directories holding only
  trusted assets can restore the old behavior with
  `StaticDir::new(..).disposition_type("inline")`. `text/html` still defaults to `inline`,
  since serving HTML documents is the point of a static file server.

### Notes

- Documentation UI compatibility with a 3.2 document, smoke-tested against the bundled Swagger
  UI v5.32.11 and the current CDN builds of the others: all four load the document, but only
  Swagger UI renders `query` operations. Scalar, RapiDoc and ReDoc display the rest of the
  document and silently omit them. Their CDN URLs are deliberately left unpinned, since no
  released build of those three renders `query` yet.

### Fixed

- TLS setup no longer panics with *"Could not automatically determine the process-level
  `CryptoProvider` from Rustls crate features"*. rustls can only pick a backend by itself when
  exactly one of its `aws-lc-rs` and `ring` features is enabled across the whole dependency
  graph, so pulling in any crate that enables the other one made `RustlsListener`,
  `QuinnListener`, `AcmeListener` and the proxy's default `HyperClient` panic. Salvo now selects
  the provider from its own features and passes it to rustls explicitly. An application that
  installed a process level provider through `CryptoProvider::install_default` still has that
  one used; Salvo itself never installs one, so applications keep full control over the
  process level default.
- `StaticDir` names a download after the file that was requested rather than the precompressed
  sidecar it was served from, so a request for `logo.svg` answered out of `logo.svg.br` no
  longer offers `Content-Disposition: attachment; filename="logo.svg.br"`.
- `PathItem` no longer duplicates operations into `extensions` when deserialized, which
  previously made a parsed path item re-serialize with repeated keys.
- OAuth2 flows are now resolved by their flow name instead of by shape, so a
  `clientCredentials` flow no longer deserializes as `Flow::Password`.
- Objects whose optional fields are skipped during serialization can now be deserialized
  again; previously round-tripping a generated document failed with `missing field` errors.
- `.svgz` files are now served with `Content-Encoding: gzip`. Their extension names both a
  media type and the coding applied to it, but an extension resolves to a single media type,
  so the response described the gzip stream as `image/svg+xml` and no client could render it.
  The gzipped X3D forms `.x3dz`, `.x3dvz` and `.x3dbz` are handled the same way. `.gz` and
  `.tgz` are unaffected, since there the gzip stream is the representation being served.
  `StaticDir` also stops serving a precompressed sidecar for such a file — a `logo.svgz.br`
  stacks a second coding on the gzip, and only the outer one can be reported.

## Historical Releases

Releases published before this changelog was introduced are available in the GitHub Releases page:
<https://github.com/salvo-rs/salvo/releases>
