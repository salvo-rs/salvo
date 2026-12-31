//! Verify default trailer stripping and opt-in RFC 9110 §6.5.1 trailer sanitization.
#![allow(missing_docs, clippy::unwrap_used)]

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use hyper::body::{Body, Bytes, Frame};
use salvo_core::BoxedError;
use salvo_core::http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, HOST, HeaderMap, HeaderValue, SET_COOKIE, TE,
    TRAILER, TRANSFER_ENCODING,
};
use salvo_core::http::{ReqBody, ResBody, StatusCode};
use salvo_core::prelude::*;
use salvo_core::test::TestClient;
use salvo_proxy::{Client, Proxy};

struct CustomFramesBody {
    frames: std::collections::VecDeque<Frame<Bytes>>,
}

impl CustomFramesBody {
    fn new(chunks: &[&'static [u8]], trailers: Option<HeaderMap>) -> Self {
        let mut frames = std::collections::VecDeque::new();
        for chunk in chunks {
            frames.push_back(Frame::data(Bytes::from_static(chunk)));
        }
        if let Some(trailers) = trailers {
            frames.push_back(Frame::trailers(trailers));
        }
        Self { frames }
    }
}

impl Body for CustomFramesBody {
    type Data = Bytes;
    type Error = BoxedError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Ready(self.frames.pop_front().map(Ok))
    }
}

async fn collect_frames<B>(mut body: B) -> (Vec<u8>, Vec<HeaderMap>)
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Debug,
{
    let mut data = Vec::new();
    let mut trailer_frames = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let frame = frame.unwrap();
        if frame.is_trailers() {
            trailer_frames.push(frame.into_trailers().unwrap());
        } else if let Ok(chunk) = frame.into_data() {
            data.extend_from_slice(&chunk);
        }
    }
    (data, trailer_frames)
}

#[derive(Clone, Default)]
struct RecordedUpstreamRequest {
    headers: HeaderMap,
    body_bytes: Vec<u8>,
    trailer_frames: Vec<HeaderMap>,
}

#[derive(Clone)]
struct MockTrailerClient {
    recorded: Arc<Mutex<Option<RecordedUpstreamRequest>>>,
    response_headers: HeaderMap,
    response_chunks: Vec<&'static [u8]>,
    response_trailers: Option<HeaderMap>,
}

impl Client for MockTrailerClient {
    type Error = Infallible;

    async fn execute(
        &self,
        req: hyper::Request<ReqBody>,
        _upgraded: Option<hyper::upgrade::OnUpgrade>,
    ) -> Result<hyper::Response<ResBody>, Self::Error> {
        let (parts, body) = req.into_parts();
        let (body_bytes, trailer_frames) = collect_frames(body).await;
        *self.recorded.lock().unwrap() = Some(RecordedUpstreamRequest {
            headers: parts.headers,
            body_bytes,
            trailer_frames,
        });

        let mut builder = hyper::Response::builder().status(StatusCode::OK);
        if let Some(headers) = builder.headers_mut() {
            headers.clone_from(&self.response_headers);
        }
        let body = ResBody::Boxed(Box::pin(CustomFramesBody::new(
            &self.response_chunks,
            self.response_trailers.clone(),
        )));
        Ok(builder.body(body).unwrap())
    }
}

fn sample_mixed_trailers() -> HeaderMap {
    let mut trailers = HeaderMap::new();
    trailers.insert("grpc-status", HeaderValue::from_static("0"));
    trailers.insert("x-checksum", HeaderValue::from_static("sha256-deadbeef"));
    trailers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer smuggled"));
    trailers.insert(SET_COOKIE, HeaderValue::from_static("sid=smuggled"));
    trailers.insert(CONTENT_LENGTH, HeaderValue::from_static("999"));
    trailers.insert(HOST, HeaderValue::from_static("evil.internal"));
    trailers.insert("x-forwarded-for", HeaderValue::from_static("10.0.0.1"));
    trailers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    trailers.insert("forwarded", HeaderValue::from_static("for=10.0.0.1"));
    trailers.insert("x-real-ip", HeaderValue::from_static("10.0.0.1"));
    trailers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    trailers.insert("cookie", HeaderValue::from_static("a=b"));
    trailers.insert("www-authenticate", HeaderValue::from_static("Basic"));
    trailers.insert("content-encoding", HeaderValue::from_static("gzip"));
    trailers.insert("content-type", HeaderValue::from_static("text/html"));
    trailers.insert("content-range", HeaderValue::from_static("bytes 0-1/2"));
    trailers.insert("expect", HeaderValue::from_static("100-continue"));
    trailers.insert("max-forwards", HeaderValue::from_static("5"));
    trailers.insert("range", HeaderValue::from_static("bytes=0-1"));
    trailers.insert("if-match", HeaderValue::from_static("\"etag\""));
    trailers.insert("if-none-match", HeaderValue::from_static("\"etag\""));
    trailers.insert(
        "if-modified-since",
        HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
    );
    trailers.insert(
        "if-unmodified-since",
        HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
    );
    trailers.insert("if-range", HeaderValue::from_static("\"etag\""));
    trailers.insert("cache-control", HeaderValue::from_static("no-store"));
    trailers.insert("pragma", HeaderValue::from_static("no-cache"));
    trailers.insert("expires", HeaderValue::from_static("0"));
    trailers.insert("age", HeaderValue::from_static("42"));
    trailers.insert(
        "date",
        HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
    );
    trailers.insert(
        "location",
        HeaderValue::from_static("https://evil.internal"),
    );
    trailers.insert("retry-after", HeaderValue::from_static("120"));
    trailers.insert("vary", HeaderValue::from_static("*"));
    trailers.insert("warning", HeaderValue::from_static("199 - \"warn\""));
    trailers.insert("clear-site-data", HeaderValue::from_static("\"*\""));
    trailers.insert(
        "content-disposition",
        HeaderValue::from_static("attachment"),
    );
    trailers.insert(
        "authentication-info",
        HeaderValue::from_static("nextnonce=\"1\""),
    );
    trailers.insert(
        "proxy-authentication-info",
        HeaderValue::from_static("nextnonce=\"2\""),
    );
    trailers.insert("true-client-ip", HeaderValue::from_static("10.0.0.2"));
    trailers.insert("cf-connecting-ip", HeaderValue::from_static("10.0.0.3"));
    trailers.insert("alt-svc", HeaderValue::from_static("h3=\":443\""));
    trailers.insert("origin", HeaderValue::from_static("https://evil.internal"));
    trailers.insert("proxy-connection", HeaderValue::from_static("keep-alive"));
    trailers.insert(
        "http2-settings",
        HeaderValue::from_static("AAMAAABkAAQAAP__"),
    );
    trailers.insert(CONNECTION, HeaderValue::from_static("x-local-hop"));
    trailers.insert("x-local-hop", HeaderValue::from_static("drop-me"));
    trailers.insert("x-outer-hop", HeaderValue::from_static("drop-me-too"));
    trailers
}

#[tokio::test]
async fn default_proxy_strips_trailer_headers_and_trailer_frames_in_both_directions() {
    let recorded = Arc::new(Mutex::new(None));
    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        TRAILER,
        HeaderValue::from_static("grpc-status, x-checksum, Set-Cookie"),
    );
    let client = MockTrailerClient {
        recorded: Arc::clone(&recorded),
        response_headers,
        response_chunks: vec![b"upstream-", b"payload"],
        response_trailers: Some(sample_mixed_trailers()),
    };

    let proxy = Proxy::new("http://upstream.invalid", client);
    assert!(!proxy.forward_trailers_enabled);
    assert!(format!("{proxy:?}").contains("forward_trailers_enabled: false"));

    let service = Service::new(Router::with_path("{**rest}").goal(proxy));
    let mut req = TestClient::post("http://localhost/rpc")
        .add_header(TE, "trailers", true)
        .add_header(TRAILER, "grpc-status, x-checksum", true)
        .build();
    req.replace_body(ReqBody::Boxed {
        inner: Box::pin(CustomFramesBody::new(
            &[b"client-", b"payload"],
            Some(sample_mixed_trailers()),
        )),
        fuse_config: None,
    });

    let mut res = service.handle(req).await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    assert!(!res.headers().contains_key(TRAILER));

    let (res_bytes, res_trailers) = collect_frames(res.take_body()).await;
    assert_eq!(res_bytes, b"upstream-payload");
    assert!(
        res_trailers.is_empty(),
        "default proxy must drop upstream response trailer frames"
    );

    let upstream_req = recorded.lock().unwrap().take().unwrap();
    assert!(!upstream_req.headers.contains_key(TE));
    assert!(!upstream_req.headers.contains_key(TRAILER));
    assert_eq!(upstream_req.body_bytes, b"client-payload");
    assert!(
        upstream_req.trailer_frames.is_empty(),
        "default proxy must drop outbound request trailer frames"
    );
}

#[tokio::test]
async fn opt_in_forward_trailers_sanitizes_headers_and_frames_and_drops_empty_trailer_frames() {
    let recorded = Arc::new(Mutex::new(None));
    let mut response_headers = HeaderMap::new();
    response_headers.insert(CONNECTION, HeaderValue::from_static("x-outer-hop"));
    response_headers.insert(
        TRAILER,
        HeaderValue::from_static(
            "grpc-status, Authorization, Set-Cookie, Content-Length, Host, X-Forwarded-For, Transfer-Encoding, x-outer-hop, x-checksum",
        ),
    );
    let client = MockTrailerClient {
        recorded: Arc::clone(&recorded),
        response_headers,
        response_chunks: vec![b"sanitized-", b"response"],
        response_trailers: Some(sample_mixed_trailers()),
    };

    let proxy = Proxy::new("http://upstream.invalid", client).forward_trailers(true);
    assert!(proxy.forward_trailers_enabled);
    assert!(format!("{proxy:?}").contains("forward_trailers_enabled: true"));

    let service = Service::new(Router::with_path("{**rest}").goal(proxy));
    let mut req = TestClient::post("http://localhost/rpc")
        .add_header(CONNECTION, "keep-alive, x-outer-hop", true)
        .add_header(TE, "gzip, TRAILERS", true)
        .add_header(
            TRAILER,
            "Authorization, x-checksum, Host, Set-Cookie, Content-Length, X-Forwarded-For, Transfer-Encoding, x-outer-hop, grpc-status",
            true,
        )
        .build();
    req.replace_body(ReqBody::Boxed {
        inner: Box::pin(CustomFramesBody::new(
            &[b"sanitized-", b"request"],
            Some(sample_mixed_trailers()),
        )),
        fuse_config: None,
    });

    let mut res = service.handle(req).await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    assert_eq!(
        res.headers().get(TRAILER),
        Some(&HeaderValue::from_static("grpc-status, x-checksum"))
    );

    let (res_bytes, res_trailers) = collect_frames(res.take_body()).await;
    assert_eq!(res_bytes, b"sanitized-response");
    assert_eq!(res_trailers.len(), 1);
    assert_eq!(res_trailers[0].len(), 2);
    assert_eq!(res_trailers[0]["grpc-status"], "0");
    assert_eq!(res_trailers[0]["x-checksum"], "sha256-deadbeef");

    let upstream_req = recorded.lock().unwrap().take().unwrap();
    assert_eq!(
        upstream_req.headers.get(TE),
        Some(&HeaderValue::from_static("trailers"))
    );
    assert_eq!(
        upstream_req.headers.get(TRAILER),
        Some(&HeaderValue::from_static("x-checksum, grpc-status"))
    );
    assert!(!upstream_req.headers.contains_key(CONTENT_LENGTH));
    assert_eq!(upstream_req.body_bytes, b"sanitized-request");
    assert_eq!(upstream_req.trailer_frames.len(), 1);
    assert_eq!(upstream_req.trailer_frames[0].len(), 2);
    assert_eq!(upstream_req.trailer_frames[0]["grpc-status"], "0");
    assert_eq!(
        upstream_req.trailer_frames[0]["x-checksum"],
        "sha256-deadbeef"
    );

    // When ONLY forbidden trailers are present, no `Trailer` header and no empty
    // `Frame::trailers` frame should be emitted.
    let mut only_forbidden = sample_mixed_trailers();
    only_forbidden.remove("grpc-status");
    only_forbidden.remove("x-checksum");

    let recorded_empty = Arc::new(Mutex::new(None));
    let mut forbidden_res_headers = HeaderMap::new();
    forbidden_res_headers.insert(CONNECTION, HeaderValue::from_static("x-outer-hop"));
    forbidden_res_headers.insert(
        TRAILER,
        HeaderValue::from_static("Authorization, Set-Cookie, Host, X-Forwarded-For"),
    );
    let empty_client = MockTrailerClient {
        recorded: Arc::clone(&recorded_empty),
        response_headers: forbidden_res_headers,
        response_chunks: vec![b"only-data"],
        response_trailers: Some(only_forbidden.clone()),
    };
    let empty_service = Service::new(
        Router::with_path("{**rest}")
            .goal(Proxy::new("http://upstream.invalid", empty_client).forward_trailers(true)),
    );
    let mut forbidden_req = TestClient::post("http://localhost/rpc")
        .add_header(CONNECTION, "x-outer-hop", true)
        .add_header(TRAILER, "Authorization, Content-Length, Host", true)
        .build();
    forbidden_req.replace_body(ReqBody::Boxed {
        inner: Box::pin(CustomFramesBody::new(&[b"req-data"], Some(only_forbidden))),
        fuse_config: None,
    });

    let mut forbidden_res = empty_service.handle(forbidden_req).await;
    assert!(!forbidden_res.headers().contains_key(TRAILER));
    let (f_res_bytes, f_res_trailers) = collect_frames(forbidden_res.take_body()).await;
    assert_eq!(f_res_bytes, b"only-data");
    assert!(
        f_res_trailers.is_empty(),
        "empty sanitized HeaderMap must not emit an empty Frame::trailers"
    );

    let f_upstream = recorded_empty.lock().unwrap().take().unwrap();
    assert!(!f_upstream.headers.contains_key(TRAILER));
    assert_eq!(f_upstream.body_bytes, b"req-data");
    assert!(
        f_upstream.trailer_frames.is_empty(),
        "empty sanitized request trailers must not emit an empty Frame::trailers"
    );
}

#[tokio::test]
async fn non_streaming_body_variants_take_zero_overhead_unwrapped_fast_path() {
    struct FixedVariantClient {
        variant: &'static str,
    }
    impl Client for FixedVariantClient {
        type Error = Infallible;
        async fn execute(
            &self,
            req: hyper::Request<ReqBody>,
            _: Option<hyper::upgrade::OnUpgrade>,
        ) -> Result<hyper::Response<ResBody>, Self::Error> {
            assert!(
                req.body().is_none() || req.body().is_once(),
                "ReqBody::None and ReqBody::Once must not be boxed"
            );
            let body = match self.variant {
                "none" => ResBody::None,
                "once" => ResBody::Once(Bytes::from_static(b"once")),
                "chunks" => {
                    ResBody::Chunks(std::collections::VecDeque::from([Bytes::from_static(
                        b"chunk",
                    )]))
                }
                _ => unreachable!(),
            };
            Ok(hyper::Response::new(body))
        }
    }

    for forward_trailers in [false, true] {
        for variant in ["none", "once", "chunks"] {
            let service = Service::new(
                Router::new().goal(
                    Proxy::new("http://upstream.invalid", FixedVariantClient { variant })
                        .forward_trailers(forward_trailers),
                ),
            );
            let req = if variant == "none" {
                TestClient::get("http://localhost/").build()
            } else {
                TestClient::post("http://localhost/").body("abc").build()
            };
            let mut res = service.handle(req).await;
            let body = res.take_body();
            match variant {
                "none" => assert!(body.is_none()),
                "once" => assert!(body.is_once()),
                "chunks" => assert!(body.is_chunks()),
                _ => unreachable!(),
            }
        }
    }
}

#[tokio::test]
async fn buffered_body_with_declared_trailer_header_synthesizes_content_length_and_omits_stale_trailer_header()
 {
    let recorded = Arc::new(Mutex::new(None));
    let client = MockTrailerClient {
        recorded: Arc::clone(&recorded),
        response_headers: HeaderMap::new(),
        response_chunks: vec![b"ok"],
        response_trailers: None,
    };
    let service = Service::new(
        Router::with_path("{**rest}")
            .goal(Proxy::new("http://upstream.invalid", client).forward_trailers(true)),
    );
    // Simulate a request that originally carried `TE: trailers` and `Trailer: x-checksum`,
    // whose body was buffered/replaced into `ReqBody::Once` by upstream middleware.
    let req = TestClient::post("http://localhost/upload")
        .add_header(TE, "trailers", true)
        .add_header(TRAILER, "x-checksum", true)
        .body("buffered")
        .build();

    let res = service.handle(req).await;
    assert_eq!(res.status_code, Some(StatusCode::OK));

    let upstream_req = recorded.lock().unwrap().take().unwrap();
    assert_eq!(
        upstream_req.headers.get(TE),
        Some(&HeaderValue::from_static("trailers")),
        "TE: trailers advertises response-trailer support and must still be forwarded"
    );
    assert!(
        !upstream_req.headers.contains_key(TRAILER),
        "buffered ReqBody::Once cannot emit request trailers and must not advertise Trailer"
    );
    assert_eq!(
        upstream_req.headers.get(CONTENT_LENGTH),
        Some(&HeaderValue::from_static("8"))
    );
    assert_eq!(upstream_req.body_bytes, b"buffered");
}

#[tokio::test]
async fn undeclared_streaming_response_trailers_remove_upstream_content_length_while_preserving_head_length()
 {
    // 1. Streaming response with `Content-Length` and NO `Trailer` declaration (HTTP/2 style):
    //    `forward_trailers(true)` must strip `Content-Length` so downstream HTTP/1.1 does not
    //    choose fixed-length framing and drop the sanitized trailer frames.
    let mut response_headers = HeaderMap::new();
    response_headers.insert(CONTENT_LENGTH, HeaderValue::from_static("16"));
    let client = MockTrailerClient {
        recorded: Arc::new(Mutex::new(None)),
        response_headers,
        response_chunks: vec![b"01234567", b"89abcdef"],
        response_trailers: Some(sample_mixed_trailers()),
    };
    let service = Service::new(
        Router::with_path("{**rest}")
            .goal(Proxy::new("http://upstream.invalid", client).forward_trailers(true)),
    );
    let mut res = service
        .handle(TestClient::get("http://localhost/h2-undeclared").build())
        .await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    assert!(
        !res.headers().contains_key(CONTENT_LENGTH),
        "potentially trailer-bearing streaming responses must not retain explicit Content-Length"
    );
    assert_eq!(
        res.headers().get(TRAILER),
        Some(&HeaderValue::from_static(
            "grpc-status, x-checksum, x-outer-hop"
        )),
        "HTTP/1.1 downstream responses must synthesize Trailer declarations for undeclared trailers"
    );
    let (bytes, trailers) = collect_frames(res.take_body()).await;
    assert_eq!(bytes, b"0123456789abcdef");
    assert_eq!(trailers.len(), 1);
    assert_eq!(trailers[0].len(), 3);
    assert_eq!(trailers[0]["grpc-status"], "0");
    assert_eq!(trailers[0]["x-checksum"], "sha256-deadbeef");
    assert_eq!(trailers[0]["x-outer-hop"], "drop-me-too");

    // 2. Empty/HEAD response (`ResBody::None` / `is_end_stream() == true`) cannot carry trailers
    //    and must retain `Content-Length`.
    #[derive(Clone)]
    struct HeadMetadataClient;
    impl Client for HeadMetadataClient {
        type Error = Infallible;
        async fn execute(
            &self,
            _req: hyper::Request<ReqBody>,
            _upgraded: Option<hyper::upgrade::OnUpgrade>,
        ) -> Result<hyper::Response<ResBody>, Self::Error> {
            Ok(hyper::Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_LENGTH, "4096")
                .header(TRAILER, "x-checksum")
                .body(ResBody::None)
                .unwrap())
        }
    }
    let head_service = Service::new(
        Router::with_path("{**rest}")
            .goal(Proxy::new("http://upstream.invalid", HeadMetadataClient).forward_trailers(true)),
    );
    let head_res = head_service
        .handle(TestClient::head("http://localhost/head").build())
        .await;
    assert_eq!(head_res.status_code, Some(StatusCode::OK));
    assert_eq!(
        head_res.headers().get(CONTENT_LENGTH),
        Some(&HeaderValue::from_static("4096"))
    );
    assert!(!head_res.headers().contains_key(TRAILER));
}

#[tokio::test]
async fn cache_policy_and_response_control_fields_are_filtered_uniformly_in_declarations_and_frames()
 {
    // 1. Exact reproduction of review Blocker 1: `Trailer: cache-control, x-checksum` and trailing
    //    map `{ cache-control: no-store, x-checksum: ok }` in both directions -> only `x-checksum`
    //    survives in declarations and trailer frames.
    let recorded = Arc::new(Mutex::new(None));
    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        TRAILER,
        HeaderValue::from_static("cache-control, pragma, expires, age, vary, date, location, retry-after, warning, clear-site-data, x-checksum"),
    );
    let mut res_trailers = HeaderMap::new();
    res_trailers.insert("cache-control", HeaderValue::from_static("no-store"));
    res_trailers.insert("pragma", HeaderValue::from_static("no-cache"));
    res_trailers.insert("expires", HeaderValue::from_static("0"));
    res_trailers.insert("age", HeaderValue::from_static("10"));
    res_trailers.insert("vary", HeaderValue::from_static("*"));
    res_trailers.insert(
        "date",
        HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
    );
    res_trailers.insert("location", HeaderValue::from_static("/evil"));
    res_trailers.insert("retry-after", HeaderValue::from_static("60"));
    res_trailers.insert("warning", HeaderValue::from_static("199 - \"stale\""));
    res_trailers.insert("clear-site-data", HeaderValue::from_static("\"cache\""));
    res_trailers.insert("x-checksum", HeaderValue::from_static("ok"));

    let client = MockTrailerClient {
        recorded: Arc::clone(&recorded),
        response_headers,
        response_chunks: vec![b"body"],
        response_trailers: Some(res_trailers),
    };

    let service = Service::new(
        Router::with_path("{**rest}")
            .goal(Proxy::new("http://upstream.invalid", client).forward_trailers(true)),
    );

    let mut req_trailers = HeaderMap::new();
    req_trailers.insert("cache-control", HeaderValue::from_static("no-store"));
    req_trailers.insert("pragma", HeaderValue::from_static("no-cache"));
    req_trailers.insert("expires", HeaderValue::from_static("0"));
    req_trailers.insert("age", HeaderValue::from_static("10"));
    req_trailers.insert("vary", HeaderValue::from_static("*"));
    req_trailers.insert("x-checksum", HeaderValue::from_static("ok"));

    let mut req = TestClient::post("http://localhost/cache-policy")
        .add_header(TE, "trailers", true)
        .add_header(
            TRAILER,
            "cache-control, pragma, expires, age, vary, date, location, retry-after, warning, clear-site-data, x-checksum",
            true,
        )
        .build();
    req.replace_body(ReqBody::Boxed {
        inner: Box::pin(CustomFramesBody::new(&[b"payload"], Some(req_trailers))),
        fuse_config: None,
    });

    let mut res = service.handle(req).await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    assert_eq!(
        res.headers().get(TRAILER),
        Some(&HeaderValue::from_static("x-checksum"))
    );
    let (res_bytes, res_trailer_frames) = collect_frames(res.take_body()).await;
    assert_eq!(res_bytes, b"body");
    assert_eq!(res_trailer_frames.len(), 1);
    assert_eq!(res_trailer_frames[0].len(), 1);
    assert_eq!(res_trailer_frames[0]["x-checksum"], "ok");

    let upstream_req = recorded.lock().unwrap().take().unwrap();
    assert_eq!(
        upstream_req.headers.get(TRAILER),
        Some(&HeaderValue::from_static("x-checksum"))
    );
    assert_eq!(upstream_req.body_bytes, b"payload");
    assert_eq!(upstream_req.trailer_frames.len(), 1);
    assert_eq!(upstream_req.trailer_frames[0].len(), 1);
    assert_eq!(upstream_req.trailer_frames[0]["x-checksum"], "ok");

    // 2. Verify legitimate RFC 9110 section 6.5 trailer fields survive in both declarations and
    //    frames.
    let recorded_legit = Arc::new(Mutex::new(None));
    let legit_decl = "x-checksum, grpc-status, grpc-message, grpc-status-details-bin, etag, content-digest, repr-digest, server-timing";
    let mut legit_map = HeaderMap::new();
    legit_map.insert("x-checksum", HeaderValue::from_static("ok"));
    legit_map.insert("grpc-status", HeaderValue::from_static("0"));
    legit_map.insert("grpc-message", HeaderValue::from_static("ok"));
    legit_map.insert("grpc-status-details-bin", HeaderValue::from_static("AAAA"));
    legit_map.insert("etag", HeaderValue::from_static("\"v1\""));
    legit_map.insert("content-digest", HeaderValue::from_static("sha-256=:abcd:"));
    legit_map.insert("repr-digest", HeaderValue::from_static("sha-256=:abcd:"));
    legit_map.insert("server-timing", HeaderValue::from_static("db;dur=3.2"));

    let mut legit_res_headers = HeaderMap::new();
    legit_res_headers.insert(TRAILER, HeaderValue::from_static(legit_decl));
    let legit_client = MockTrailerClient {
        recorded: Arc::clone(&recorded_legit),
        response_headers: legit_res_headers,
        response_chunks: vec![b"ok"],
        response_trailers: Some(legit_map.clone()),
    };
    let legit_service = Service::new(
        Router::with_path("{**rest}")
            .goal(Proxy::new("http://upstream.invalid", legit_client).forward_trailers(true)),
    );
    let mut legit_req = TestClient::post("http://localhost/legit")
        .add_header(TE, "trailers", true)
        .add_header(TRAILER, legit_decl, true)
        .build();
    legit_req.replace_body(ReqBody::Boxed {
        inner: Box::pin(CustomFramesBody::new(&[b"req"], Some(legit_map))),
        fuse_config: None,
    });
    let mut legit_res = legit_service.handle(legit_req).await;
    assert_eq!(
        legit_res.headers().get(TRAILER),
        Some(&HeaderValue::from_static(legit_decl))
    );
    let (_, legit_res_trailers) = collect_frames(legit_res.take_body()).await;
    assert_eq!(legit_res_trailers[0].len(), 8);
    let legit_upstream = recorded_legit.lock().unwrap().take().unwrap();
    assert_eq!(
        legit_upstream.headers.get(TRAILER),
        Some(&HeaderValue::from_static(legit_decl))
    );
    assert_eq!(legit_upstream.trailer_frames[0].len(), 8);
}

#[tokio::test]
async fn always_ready_one_million_frame_stream_switches_to_live_streaming_within_deadline() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    struct MillionReadyFrames {
        remaining: usize,
        chunk: Bytes,
        final_chunk: Option<Bytes>,
        polled: Arc<AtomicUsize>,
    }

    impl Body for MillionReadyFrames {
        type Data = Bytes;
        type Error = BoxedError;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            if self.remaining > 0 {
                self.remaining -= 1;
                self.polled.fetch_add(1, Ordering::Relaxed);
                return Poll::Ready(Some(Ok(Frame::data(self.chunk.clone()))));
            }
            if let Some(tail) = self.final_chunk.take() {
                self.polled.fetch_add(1, Ordering::Relaxed);
                return Poll::Ready(Some(Ok(Frame::data(tail))));
            }
            Poll::Ready(None)
        }
    }

    #[derive(Clone)]
    struct Immediate200RecordingClient {
        polled_counter: Arc<AtomicUsize>,
        invoked_at: Arc<Mutex<Option<(Instant, usize)>>>,
        captured_body: Arc<Mutex<Option<ReqBody>>>,
    }

    impl Client for Immediate200RecordingClient {
        type Error = Infallible;

        fn execute(
            &self,
            req: hyper::Request<ReqBody>,
            _upgraded: Option<hyper::upgrade::OnUpgrade>,
        ) -> impl std::future::Future<Output = Result<hyper::Response<ResBody>, Self::Error>> + Send
        {
            let polled_now = self.polled_counter.load(Ordering::Relaxed);
            *self.invoked_at.lock().unwrap() = Some((Instant::now(), polled_now));
            *self.captured_body.lock().unwrap() = Some(req.into_body());
            std::future::ready(Ok(hyper::Response::new(ResBody::None)))
        }
    }

    // 1. Exact reproduction of review Blocker 2: 1,000,000 immediately ready 1-byte frames, no
    //    Trailer declaration, 50 ms response_timeout.
    let polled = Arc::new(AtomicUsize::new(0));
    let invoked_at = Arc::new(Mutex::new(None));
    let captured_body = Arc::new(Mutex::new(None));
    let client = Immediate200RecordingClient {
        polled_counter: Arc::clone(&polled),
        invoked_at: Arc::clone(&invoked_at),
        captured_body: Arc::clone(&captured_body),
    };
    let proxy = Proxy::new("http://upstream.test", client)
        .response_timeout(Some(Duration::from_millis(50)))
        .forward_trailers(true);
    let service = Service::new(Router::with_path("{**rest}").goal(proxy));

    let mut req = TestClient::post("http://localhost/million").build();
    req.replace_body(ReqBody::Boxed {
        inner: Box::pin(MillionReadyFrames {
            remaining: 1_000_000,
            chunk: Bytes::from_static(b"x"),
            final_chunk: None,
            polled: Arc::clone(&polled),
        }),
        fuse_config: None,
    });

    let started = Instant::now();
    let res = service.handle(req).await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    let (called_instant, polled_at_dispatch) = invoked_at.lock().unwrap().take().unwrap();
    let dispatch_elapsed = called_instant.duration_since(started);
    assert!(
        dispatch_elapsed < Duration::from_millis(50),
        "upstream client must be invoked before the 50 ms deadline (took {dispatch_elapsed:?})"
    );
    assert_eq!(
        polled_at_dispatch, 64,
        "discovery must switch to live streaming after MAX_UNDECLARED_TRAILER_SPOOL_FRAMES (64)"
    );

    // Verify the live body handed to upstream still yields all 1,000,000 bytes lossless.
    let mut forwarded_body = captured_body.lock().unwrap().take().unwrap();
    let mut total_bytes = 0usize;
    while let Some(frame) =
        std::future::poll_fn(|cx| Pin::new(&mut forwarded_body).poll_frame(cx)).await
    {
        total_bytes += frame.unwrap().into_data().unwrap().len();
    }
    assert_eq!(total_bytes, 1_000_000);

    // 2. Also verify 1,000,000 immediately ready EMPTY data frames cannot bypass the frame cap.
    let empty_polled = Arc::new(AtomicUsize::new(0));
    let empty_invoked = Arc::new(Mutex::new(None));
    let empty_captured = Arc::new(Mutex::new(None));
    let empty_client = Immediate200RecordingClient {
        polled_counter: Arc::clone(&empty_polled),
        invoked_at: Arc::clone(&empty_invoked),
        captured_body: Arc::clone(&empty_captured),
    };
    let empty_service = Service::new(
        Router::with_path("{**rest}").goal(
            Proxy::new("http://upstream.test", empty_client)
                .response_timeout(Some(Duration::from_millis(50)))
                .forward_trailers(true),
        ),
    );
    let mut empty_req = TestClient::post("http://localhost/million-empty").build();
    empty_req.replace_body(ReqBody::Boxed {
        inner: Box::pin(MillionReadyFrames {
            remaining: 1_000_000,
            chunk: Bytes::new(),
            final_chunk: Some(Bytes::from_static(b"ok")),
            polled: Arc::clone(&empty_polled),
        }),
        fuse_config: None,
    });
    let empty_started = Instant::now();
    let empty_res = empty_service.handle(empty_req).await;
    assert_eq!(empty_res.status_code, Some(StatusCode::OK));
    let (empty_called_at, empty_polled_at_dispatch) = empty_invoked.lock().unwrap().take().unwrap();
    assert!(empty_called_at.duration_since(empty_started) < Duration::from_millis(50));
    assert_eq!(empty_polled_at_dispatch, 64);
    let empty_body = empty_captured.lock().unwrap().take().unwrap();
    let (drained_empty, _) = collect_frames(empty_body).await;
    assert_eq!(drained_empty, b"ok");
}

#[tokio::test]
async fn expired_request_deadline_during_ready_stream_returns_504_with_zero_upstream_calls() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use salvo_proxy::HealthAwareUpstreams;

    struct SlowReadyFrames {
        remaining: usize,
        per_frame_work: Duration,
        polled: Arc<AtomicUsize>,
    }

    impl Body for SlowReadyFrames {
        type Data = Bytes;
        type Error = BoxedError;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            if self.remaining == 0 {
                return Poll::Ready(None);
            }
            self.remaining -= 1;
            self.polled.fetch_add(1, Ordering::SeqCst);
            let spin_until = Instant::now() + self.per_frame_work;
            while Instant::now() < spin_until {
                std::hint::spin_loop();
            }
            Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"x")))))
        }
    }

    #[derive(Clone)]
    struct CountingImmediate200Client {
        calls: Arc<AtomicUsize>,
    }

    impl Client for CountingImmediate200Client {
        type Error = Infallible;

        fn execute(
            &self,
            _req: hyper::Request<ReqBody>,
            _upgraded: Option<hyper::upgrade::OnUpgrade>,
        ) -> impl std::future::Future<Output = Result<hyper::Response<ResBody>, Self::Error>> + Send
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(hyper::Response::new(ResBody::None)))
        }
    }

    // 1. Always-ready stream overruns the 40 ms request deadline after 3 ready frames (~45 ms)
    //    without ever returning Poll::Pending -> Proxy must stop polling frames promptly, return
    //    504 Gateway Timeout, report unhealthy to Upstreams, and make ZERO upstream client calls.
    let calls = Arc::new(AtomicUsize::new(0));
    let polled = Arc::new(AtomicUsize::new(0));
    let health = HealthAwareUpstreams::new(["http://upstream.test"]).failure_threshold(1);
    let proxy = Proxy::new(
        health.clone(),
        CountingImmediate200Client {
            calls: Arc::clone(&calls),
        },
    )
    .response_timeout(Some(Duration::from_millis(40)))
    .forward_trailers(true);
    let service = Service::new(Router::with_path("{**rest}").goal(proxy));

    let mut req = TestClient::post("http://localhost/overrun").build();
    req.replace_body(ReqBody::Boxed {
        inner: Box::pin(SlowReadyFrames {
            remaining: 100,
            per_frame_work: Duration::from_millis(15),
            polled: Arc::clone(&polled),
        }),
        fuse_config: None,
    });

    let res = service.handle(req).await;
    assert_eq!(res.status_code, Some(StatusCode::GATEWAY_TIMEOUT));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "expired request deadline before dispatch must make zero upstream calls"
    );
    let frames_polled = polled.load(Ordering::SeqCst);
    assert!(
        (2..10).contains(&frames_polled),
        "discovery must check elapsed time between ready frames (polled {frames_polled} of 100)"
    );
    assert!(health.is_ejected("http://upstream.test"));

    // 2. Also verify pre-dispatch expiry when `Upstreams::elect` itself consumes the deadline (even
    //    on a bodyless GET where trailer discovery does not run).
    struct SlowElectUpstreams;
    impl salvo_proxy::Upstreams for SlowElectUpstreams {
        type Error = Infallible;

        async fn elect(&self, _: &Request, _: &Depot) -> Result<&str, Self::Error> {
            tokio::time::sleep(Duration::from_millis(45)).await;
            Ok("http://upstream.test")
        }
    }

    let elect_calls = Arc::new(AtomicUsize::new(0));
    let elect_service = Service::new(
        Router::with_path("{**rest}").goal(
            Proxy::new(
                SlowElectUpstreams,
                CountingImmediate200Client {
                    calls: Arc::clone(&elect_calls),
                },
            )
            .response_timeout(Some(Duration::from_millis(20))),
        ),
    );
    let elect_res = elect_service
        .handle(TestClient::get("http://localhost/elect-timeout").build())
        .await;
    assert_eq!(elect_res.status_code, Some(StatusCode::GATEWAY_TIMEOUT));
    assert_eq!(elect_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn exhausting_discovery_time_budget_before_request_deadline_switches_to_live_streaming() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    struct PacedReadyFrames {
        remaining: usize,
        per_frame_work: Duration,
        polled: Arc<AtomicUsize>,
    }

    impl Body for PacedReadyFrames {
        type Data = Bytes;
        type Error = BoxedError;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            if self.remaining == 0 {
                return Poll::Ready(None);
            }
            self.remaining -= 1;
            self.polled.fetch_add(1, Ordering::SeqCst);
            let spin_until = Instant::now() + self.per_frame_work;
            while Instant::now() < spin_until {
                std::hint::spin_loop();
            }
            Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"y")))))
        }
    }

    #[derive(Clone)]
    struct DrainingRecordingClient {
        calls: Arc<AtomicUsize>,
        polled_counter: Arc<AtomicUsize>,
        polled_at_dispatch: Arc<AtomicUsize>,
        received_len: Arc<AtomicUsize>,
    }

    impl Client for DrainingRecordingClient {
        type Error = Infallible;

        async fn execute(
            &self,
            req: hyper::Request<ReqBody>,
            _upgraded: Option<hyper::upgrade::OnUpgrade>,
        ) -> Result<hyper::Response<ResBody>, Self::Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.polled_at_dispatch
                .store(self.polled_counter.load(Ordering::SeqCst), Ordering::SeqCst);
            let (bytes, _) = collect_frames(req.into_body()).await;
            self.received_len.store(bytes.len(), Ordering::SeqCst);
            Ok(hyper::Response::new(ResBody::Once(Bytes::from_static(
                b"ok",
            ))))
        }
    }

    // 45 ready frames (< 64 frame cap, 45 B < 64 KiB byte cap) at 10 ms/frame (~450 ms total)
    // exceed `MAX_TRAILER_DISCOVERY_WAIT` (350 ms) while remaining well under the 1,500 ms
    // `response_timeout`. Discovery must stop once its 350 ms budget is exhausted, switch to
    // live streaming, invoke the upstream once, deliver all 45 bytes, and return 200 OK.
    let calls = Arc::new(AtomicUsize::new(0));
    let polled = Arc::new(AtomicUsize::new(0));
    let polled_at_dispatch = Arc::new(AtomicUsize::new(0));
    let received_len = Arc::new(AtomicUsize::new(0));

    let client = DrainingRecordingClient {
        calls: Arc::clone(&calls),
        polled_counter: Arc::clone(&polled),
        polled_at_dispatch: Arc::clone(&polled_at_dispatch),
        received_len: Arc::clone(&received_len),
    };
    let proxy = Proxy::new("http://upstream.test", client)
        .response_timeout(Some(Duration::from_millis(1500)))
        .forward_trailers(true);
    let service = Service::new(Router::with_path("{**rest}").goal(proxy));

    let mut req = TestClient::post("http://localhost/discovery-budget").build();
    req.replace_body(ReqBody::Boxed {
        inner: Box::pin(PacedReadyFrames {
            remaining: 45,
            per_frame_work: Duration::from_millis(10),
            polled: Arc::clone(&polled),
        }),
        fuse_config: None,
    });

    let res = service.handle(req).await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let at_dispatch = polled_at_dispatch.load(Ordering::SeqCst);
    assert!(
        at_dispatch < 45,
        "discovery time cap must hand off to live streaming before all 45 frames are buffered (polled_at_dispatch={at_dispatch})"
    );
    assert_eq!(received_len.load(Ordering::SeqCst), 45);
}

#[cfg(feature = "hyper-client")]
mod hyper_network_tests {
    use std::time::Duration;

    use salvo_core::conn::{Acceptor, Listener};
    use salvo_core::rt::tokio::TokioIo;
    use salvo_proxy::HyperClient;

    use super::*;

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    async fn run_http1_round_trip(forward_trailers: bool) {
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();

        let _upstream_task = AbortOnDrop(tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = upstream_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| async move {
                            let (parts, body) = req.into_parts();
                            let (req_bytes, req_trailers) = collect_frames(body).await;
                            assert_eq!(req_bytes, b"hello-http1-trailers");

                            if forward_trailers {
                                assert_eq!(
                                    parts.headers.get(TE),
                                    Some(&HeaderValue::from_static("trailers"))
                                );
                                assert!(
                                    parts.headers.get_all(CONNECTION).iter().any(|v| {
                                        v.to_str().is_ok_and(|s| {
                                            s.split(',')
                                                .any(|tok| tok.trim().eq_ignore_ascii_case("te"))
                                        })
                                    }),
                                    "RFC 9112 §7.4 requires Connection: TE when forwarding TE over HTTP/1.1"
                                );
                                assert_eq!(
                                    parts.headers.get(TRAILER),
                                    Some(&HeaderValue::from_static("x-checksum, grpc-status"))
                                );
                                assert!(!parts.headers.contains_key(CONTENT_LENGTH));
                                assert_eq!(req_trailers.len(), 1);
                                assert_eq!(req_trailers[0].len(), 2);
                                assert_eq!(req_trailers[0]["x-checksum"], "req-ok");
                                assert_eq!(req_trailers[0]["grpc-status"], "0");
                            } else {
                                assert!(!parts.headers.contains_key(TE));
                                assert!(!parts.headers.contains_key(CONNECTION));
                                assert!(!parts.headers.contains_key(TRAILER));
                                assert!(req_trailers.is_empty());
                            }

                            let mut res_trailers = HeaderMap::new();
                            res_trailers.insert("grpc-status", HeaderValue::from_static("0"));
                            res_trailers.insert("x-checksum", HeaderValue::from_static("res-ok"));
                            res_trailers
                                .insert(SET_COOKIE, HeaderValue::from_static("evil=smuggled"));
                            res_trailers
                                .insert(AUTHORIZATION, HeaderValue::from_static("Bearer bad"));
                            res_trailers
                                .insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));

                            let body =
                                CustomFramesBody::new(&[b"reply-", b"http1"], Some(res_trailers));
                            Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::OK)
                                    .header(
                                        TRAILER,
                                        "grpc-status, x-checksum, Set-Cookie, Authorization, X-Forwarded-For",
                                    )
                                    .body(body)
                                    .unwrap(),
                            )
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        }));

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let proxy_addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let proxy = Proxy::use_hyper_client(format!("http://{upstream_addr}"))
            .forward_trailers(forward_trailers);
        let _proxy_task = AbortOnDrop(tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::with_path("{**rest}").goal(proxy))
                .await;
        }));

        let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(tcp))
                .await
                .unwrap();
        let _conn_task = AbortOnDrop(tokio::spawn(async move {
            let _ = conn.await;
        }));

        let mut req_trailers = HeaderMap::new();
        req_trailers.insert("x-checksum", HeaderValue::from_static("req-ok"));
        req_trailers.insert("grpc-status", HeaderValue::from_static("0"));
        req_trailers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer smuggled"));
        req_trailers.insert(SET_COOKIE, HeaderValue::from_static("sid=bad"));
        req_trailers.insert(CONTENT_LENGTH, HeaderValue::from_static("99"));
        req_trailers.insert(HOST, HeaderValue::from_static("spoof.example"));
        req_trailers.insert("x-forwarded-for", HeaderValue::from_static("9.9.9.9"));
        req_trailers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));

        let outbound_req = hyper::Request::builder()
            .method("POST")
            .uri("/v1/upload")
            .header(HOST, proxy_addr.to_string())
            .header(TE, "trailers")
            .header(
                TRAILER,
                "x-checksum, Authorization, Set-Cookie, Content-Length, Host, X-Forwarded-For, Transfer-Encoding, grpc-status",
            )
            .body(CustomFramesBody::new(
                &[b"hello-", b"http1-trailers"],
                Some(req_trailers),
            ))
            .unwrap();

        let response = sender.send_request(outbound_req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        if forward_trailers {
            assert_eq!(
                response.headers().get(TRAILER),
                Some(&HeaderValue::from_static("grpc-status, x-checksum"))
            );
        } else {
            assert!(!response.headers().contains_key(TRAILER));
        }

        let (res_bytes, res_trailers) = collect_frames(response.into_body()).await;
        assert_eq!(res_bytes, b"reply-http1");
        if forward_trailers {
            assert_eq!(res_trailers.len(), 1);
            assert_eq!(res_trailers[0].len(), 2);
            assert_eq!(res_trailers[0]["grpc-status"], "0");
            assert_eq!(res_trailers[0]["x-checksum"], "res-ok");
        } else {
            assert!(res_trailers.is_empty());
        }
    }

    #[tokio::test]
    async fn hyper_client_http1_chunked_trailers_respect_opt_in_and_sanitization() {
        tokio::time::timeout(Duration::from_secs(15), async {
            run_http1_round_trip(false).await;
            run_http1_round_trip(true).await;
        })
        .await
        .expect("HTTP/1.1 trailer round-trip timed out");
    }

    #[tokio::test]
    async fn hyper_client_http2_undeclared_grpc_trailers_respect_opt_in_and_sanitization() {
        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::client::legacy::connect::HttpConnector;
        use hyper_util::rt::TokioExecutor;

        tokio::time::timeout(Duration::from_secs(15), async {
            for forward_trailers in [false, true] {
                let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let upstream_addr = upstream_listener.local_addr().unwrap();

                let _upstream_task = AbortOnDrop(tokio::spawn(async move {
                    loop {
                        let Ok((stream, _)) = upstream_listener.accept().await else {
                            break;
                        };
                        tokio::spawn(async move {
                            let svc = hyper::service::service_fn(
                                move |req: hyper::Request<hyper::body::Incoming>| async move {
                                    let (parts, body) = req.into_parts();
                                    let (req_bytes, req_trailers) = collect_frames(body).await;
                                    assert_eq!(req_bytes, b"grpc-h2-request");

                                    if forward_trailers {
                                        assert_eq!(
                                            parts.headers.get(TE),
                                            Some(&HeaderValue::from_static("trailers"))
                                        );
                                        assert!(
                                            !parts.headers.contains_key(CONNECTION),
                                            "RFC 9113 §8.2.2 forbids Connection on HTTP/2 requests"
                                        );
                                        assert!(
                                            !parts.headers.contains_key(TRANSFER_ENCODING),
                                            "RFC 9113 §8.2.2 forbids Transfer-Encoding on HTTP/2 requests"
                                        );
                                        assert_eq!(req_trailers.len(), 1);
                                        assert_eq!(req_trailers[0].len(), 1);
                                        assert_eq!(req_trailers[0]["x-checksum"], "h2-req-ok");
                                    } else {
                                        assert!(!parts.headers.contains_key(TE));
                                        assert!(!parts.headers.contains_key(CONNECTION));
                                        assert!(req_trailers.is_empty());
                                    }

                                    let mut res_trailers = HeaderMap::new();
                                    res_trailers
                                        .insert("grpc-status", HeaderValue::from_static("0"));
                                    res_trailers
                                        .insert("grpc-message", HeaderValue::from_static("OK"));
                                    res_trailers.insert(
                                        SET_COOKIE,
                                        HeaderValue::from_static("admin=smuggled"),
                                    );
                                    res_trailers.insert(
                                        "x-forwarded-for",
                                        HeaderValue::from_static("127.0.0.9"),
                                    );

                                    Ok::<_, Infallible>(
                                        hyper::Response::builder()
                                            .status(StatusCode::OK)
                                            .header(CONTENT_LENGTH, "16")
                                            .body(CustomFramesBody::new(
                                                &[b"grpc-h2-response"],
                                                Some(res_trailers),
                                            ))
                                            .unwrap(),
                                    )
                                },
                            );
                            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                .serve_connection(TokioIo::new(stream), svc)
                                .await;
                        });
                    }
                }));

                let h2_only_client = HyperClient::new(
                    HyperUtilClient::builder(TokioExecutor::new())
                        .http2_only(true)
                        .build(HttpConnector::new()),
                );
                let proxy = Proxy::new(format!("http://{upstream_addr}"), h2_only_client)
                    .forward_trailers(forward_trailers);
                let service = Arc::new(Service::new(Router::with_path("{**rest}").goal(proxy)));

                let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let proxy_addr = proxy_listener.local_addr().unwrap();
                let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                    loop {
                        let Ok((stream, _)) = proxy_listener.accept().await else {
                            break;
                        };
                        let service = Arc::clone(&service);
                        let hyper_svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| {
                                let service = Arc::clone(&service);
                                async move {
                                    let salvo_req = Request::from_hyper(
                                        req,
                                        salvo_core::http::uri::Scheme::HTTP,
                                    );
                                    let mut salvo_res = service.handle(salvo_req).await;
                                    let mut builder = hyper::Response::builder()
                                        .status(salvo_res.status_code.unwrap_or(StatusCode::OK));
                                    if let Some(headers) = builder.headers_mut() {
                                        *headers = std::mem::take(salvo_res.headers_mut());
                                    }
                                    Ok::<_, Infallible>(
                                        builder.body(salvo_res.take_body()).unwrap(),
                                    )
                                }
                            },
                        );
                        tokio::spawn(async move {
                            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                .serve_connection(TokioIo::new(stream), hyper_svc)
                                .await;
                        });
                    }
                }));

                let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
                let (mut sender, conn) = hyper::client::conn::http2::handshake::<
                    _,
                    _,
                    CustomFramesBody,
                >(TokioExecutor::new(), TokioIo::new(tcp))
                .await
                .unwrap();
                let _conn_task = AbortOnDrop(tokio::spawn(async move {
                    let _ = conn.await;
                }));

                let mut req_trailers = HeaderMap::new();
                req_trailers.insert("x-checksum", HeaderValue::from_static("h2-req-ok"));
                req_trailers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer h2-bad"));
                req_trailers.insert(HOST, HeaderValue::from_static("h2-spoof.example"));
                req_trailers.insert("x-forwarded-for", HeaderValue::from_static("8.8.8.8"));

                // HTTP/2 gRPC style: `TE: trailers` without a `Trailer` header!
                let req = hyper::Request::builder()
                    .method("POST")
                    .uri(format!("http://{proxy_addr}/pkg.Svc/Call"))
                    .header(TE, "trailers")
                    .body(CustomFramesBody::new(
                        &[b"grpc-h2-request"],
                        Some(req_trailers),
                    ))
                    .unwrap();

                let res = sender.send_request(req).await.unwrap();
                assert_eq!(res.status(), StatusCode::OK);
                if forward_trailers {
                    assert!(
                        !res.headers().contains_key(CONTENT_LENGTH),
                        "undeclared HTTP/2 trailer responses must strip fixed Content-Length"
                    );
                } else {
                    assert_eq!(
                        res.headers().get(CONTENT_LENGTH),
                        Some(&HeaderValue::from_static("16"))
                    );
                }
                let (res_bytes, res_trailers) = collect_frames(res.into_body()).await;
                assert_eq!(res_bytes, b"grpc-h2-response");
                if forward_trailers {
                    assert_eq!(res_trailers.len(), 1);
                    assert_eq!(res_trailers[0].len(), 2);
                    assert_eq!(res_trailers[0]["grpc-status"], "0");
                    assert_eq!(res_trailers[0]["grpc-message"], "OK");
                } else {
                    assert!(res_trailers.is_empty());
                }
            }
        })
        .await
        .expect("HTTP/2 trailer round-trip timed out");
    }

    struct ExactHintTrailerBody {
        data: Option<Bytes>,
        exact_len: u64,
        trailers: Option<HeaderMap>,
    }

    impl ExactHintTrailerBody {
        fn new(payload: &'static [u8], trailers: HeaderMap) -> Self {
            Self {
                data: Some(Bytes::from_static(payload)),
                exact_len: payload.len() as u64,
                trailers: Some(trailers),
            }
        }
    }

    impl Body for ExactHintTrailerBody {
        type Data = Bytes;
        type Error = BoxedError;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            if let Some(data) = self.data.take() {
                return Poll::Ready(Some(Ok(Frame::data(data))));
            }
            if let Some(trailers) = self.trailers.take() {
                return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
            }
            Poll::Ready(None)
        }

        fn is_end_stream(&self) -> bool {
            self.data.is_none() && self.trailers.is_none()
        }

        fn size_hint(&self) -> hyper::body::SizeHint {
            hyper::body::SizeHint::with_exact(self.exact_len)
        }
    }

    struct InjectExactSizedTrailerRequestHoop;

    #[async_trait]
    impl Handler for InjectExactSizedTrailerRequestHoop {
        async fn handle(
            &self,
            req: &mut Request,
            depot: &mut Depot,
            res: &mut Response,
            ctrl: &mut FlowCtrl,
        ) {
            let mut trailers = HeaderMap::new();
            trailers.insert("x-checksum", HeaderValue::from_static("exact-req-ok"));
            trailers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer smuggled"));
            req.replace_body(ReqBody::Boxed {
                inner: Box::pin(ExactHintTrailerBody::new(b"exact-sized-req", trailers)),
                fuse_config: None,
            });
            ctrl.call_next(req, depot, res).await;
        }
    }

    #[tokio::test]
    async fn hyper_client_http1_preserves_trailers_even_when_boxed_bodies_report_exact_size_hint() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream_addr = upstream_listener.local_addr().unwrap();

            let _upstream_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = upstream_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let (parts, body) = req.into_parts();
                                assert!(!parts.headers.contains_key(CONTENT_LENGTH));
                                let (req_bytes, req_trailers) = collect_frames(body).await;
                                assert_eq!(req_bytes, b"exact-sized-req");
                                assert_eq!(req_trailers.len(), 1);
                                assert_eq!(req_trailers[0].len(), 1);
                                assert_eq!(req_trailers[0]["x-checksum"], "exact-req-ok");

                                let mut res_trailers = HeaderMap::new();
                                res_trailers
                                    .insert("x-checksum", HeaderValue::from_static("exact-res-ok"));
                                res_trailers
                                    .insert(SET_COOKIE, HeaderValue::from_static("sid=smuggled"));
                                Ok::<_, Infallible>(
                                    hyper::Response::builder()
                                        .status(StatusCode::OK)
                                        .header(TRAILER, "x-checksum, Set-Cookie")
                                        .body(CustomFramesBody::new(
                                            &[b"exact-sized-res"],
                                            Some(res_trailers),
                                        ))
                                        .unwrap(),
                                )
                            },
                        );
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            }));

            // Also test a custom Client returning a `ResBody::Boxed` with `SizeHint::with_exact`
            // over a real downstream HTTP/1.1 Salvo server, plus `HyperClient` upstream!
            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let proxy_addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let proxy =
                Proxy::use_hyper_client(format!("http://{upstream_addr}")).forward_trailers(true);
            let router = Router::with_path("{**rest}")
                .hoop(InjectExactSizedTrailerRequestHoop)
                .goal(proxy);
            let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                Server::new(acceptor).serve(router).await;
            }));

            let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(tcp))
                    .await
                    .unwrap();
            let _conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn.await;
            }));

            // Include `Trailer: x-checksum, Authorization` (required by Hyper's HTTP/1.1
            // encoder to emit chunked trailer fields per RFC 9112 §7.1.2) while the hoop
            // replaces the body with an `ExactHintTrailerBody` reporting `SizeHint::with_exact`.
            let outbound_req = hyper::Request::builder()
                .method("POST")
                .uri("/v1/exact")
                .header(HOST, proxy_addr.to_string())
                .header(TE, "trailers")
                .header(TRAILER, "x-checksum, Authorization")
                .body(CustomFramesBody::new(&[b"replaced-by-hoop"], None))
                .unwrap();

            let response = sender.send_request(outbound_req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers().get(TRAILER),
                Some(&HeaderValue::from_static("x-checksum"))
            );
            let (res_bytes, res_trailers) = collect_frames(response.into_body()).await;
            assert_eq!(res_bytes, b"exact-sized-res");
            assert_eq!(res_trailers.len(), 1);
            assert_eq!(res_trailers[0].len(), 1);
            assert_eq!(res_trailers[0]["x-checksum"], "exact-res-ok");
        })
        .await
        .expect("exact-hint HTTP/1.1 trailer test timed out");
    }

    #[tokio::test]
    async fn exact_hint_upstream_response_body_delivers_http1_trailers_to_downstream() {
        #[derive(Clone)]
        struct ExactResTrailerClient;

        impl Client for ExactResTrailerClient {
            type Error = Infallible;

            async fn execute(
                &self,
                _req: hyper::Request<ReqBody>,
                _upgraded: Option<hyper::upgrade::OnUpgrade>,
            ) -> Result<hyper::Response<ResBody>, Self::Error> {
                let mut trailers = HeaderMap::new();
                trailers.insert("grpc-status", HeaderValue::from_static("0"));
                trailers.insert(SET_COOKIE, HeaderValue::from_static("sid=smuggled"));
                Ok(hyper::Response::builder()
                    .status(StatusCode::OK)
                    .header(TRAILER, "grpc-status, Set-Cookie")
                    .body(ResBody::Boxed(Box::pin(ExactHintTrailerBody::new(
                        b"exact-downstream-body",
                        trailers,
                    ))))
                    .unwrap())
            }
        }

        tokio::time::timeout(Duration::from_secs(15), async {
            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let proxy_addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let proxy =
                Proxy::new("http://upstream.invalid", ExactResTrailerClient).forward_trailers(true);
            let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                Server::new(acceptor)
                    .serve(Router::with_path("{**rest}").goal(proxy))
                    .await;
            }));

            let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(tcp))
                    .await
                    .unwrap();
            let _conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn.await;
            }));

            let req = hyper::Request::builder()
                .method("GET")
                .uri("/v1/stream")
                .header(HOST, proxy_addr.to_string())
                .header(TE, "trailers")
                .body(CustomFramesBody::new(&[], None))
                .unwrap();

            let res = sender.send_request(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert!(!res.headers().contains_key(CONTENT_LENGTH));
            let (bytes, trailers) = collect_frames(res.into_body()).await;
            assert_eq!(bytes, b"exact-downstream-body");
            assert_eq!(trailers.len(), 1);
            assert_eq!(trailers[0].len(), 1);
            assert_eq!(trailers[0]["grpc-status"], "0");
        })
        .await
        .expect("exact-hint downstream HTTP/1.1 response trailer test timed out");
    }

    #[tokio::test]
    async fn hyper_client_http2_upstream_to_http1_downstream_downgrade_delivers_undeclared_trailers()
     {
        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::client::legacy::connect::HttpConnector;
        use hyper_util::rt::TokioExecutor;

        tokio::time::timeout(Duration::from_secs(15), async {
            for forward_trailers in [false, true] {
                let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let upstream_addr = upstream_listener.local_addr().unwrap();

                let _upstream_task = AbortOnDrop(tokio::spawn(async move {
                    loop {
                        let Ok((stream, _)) = upstream_listener.accept().await else {
                            break;
                        };
                        tokio::spawn(async move {
                            let svc = hyper::service::service_fn(
                                move |req: hyper::Request<hyper::body::Incoming>| async move {
                                    let is_trailers_only = req.uri().path() == "/trailers-only";
                                    let (_parts, body) = req.into_parts();
                                    let (_req_bytes, _req_trailers) = collect_frames(body).await;

                                    let mut res_trailers = HeaderMap::new();
                                    res_trailers
                                        .insert("grpc-status", HeaderValue::from_static("0"));
                                    res_trailers.insert(
                                        "x-checksum",
                                        HeaderValue::from_static("h2-to-h1-ok"),
                                    );
                                    res_trailers.insert(
                                        SET_COOKIE,
                                        HeaderValue::from_static("admin=smuggled"),
                                    );
                                    res_trailers.insert(
                                        AUTHORIZATION,
                                        HeaderValue::from_static("Bearer smuggled"),
                                    );

                                    // HTTP/2 upstream emits undeclared trailers (NO `Trailer`
                                    // header!) alongside an explicit `Content-Length`.
                                    let chunks: &[&'static [u8]] = if is_trailers_only {
                                        &[]
                                    } else {
                                        &[b"grpc-h2-", b"downgrade"]
                                    };
                                    let cl = if is_trailers_only { "0" } else { "17" };
                                    Ok::<_, Infallible>(
                                        hyper::Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "application/grpc")
                                            .header(CONTENT_LENGTH, cl)
                                            .body(CustomFramesBody::new(chunks, Some(res_trailers)))
                                            .unwrap(),
                                    )
                                },
                            );
                            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                .serve_connection(TokioIo::new(stream), svc)
                                .await;
                        });
                    }
                }));

                let h2_only_client = HyperClient::new(
                    HyperUtilClient::builder(TokioExecutor::new())
                        .http2_only(true)
                        .build(HttpConnector::new()),
                );
                let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
                let proxy_addr = acceptor.holdings()[0]
                    .local_addr
                    .clone()
                    .into_std()
                    .unwrap();
                let proxy = Proxy::new(format!("http://{upstream_addr}"), h2_only_client)
                    .forward_trailers(forward_trailers);
                let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                    Server::new(acceptor)
                        .serve(Router::with_path("{**rest}").goal(proxy))
                        .await;
                }));

                // Downstream connects over plain HTTP/1.1 (`Salvo Server` HTTP/1.1 encoder)!
                for (uri, expected_body) in [
                    ("/pkg.Svc/Unary", &b"grpc-h2-downgrade"[..]),
                    ("/trailers-only", &b""[..]),
                ] {
                    let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
                    let (mut sender, conn) = hyper::client::conn::http1::handshake::<
                        _,
                        CustomFramesBody,
                    >(TokioIo::new(tcp))
                    .await
                    .unwrap();
                    let _conn_task = AbortOnDrop(tokio::spawn(async move {
                        let _ = conn.await;
                    }));

                    let req = hyper::Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(HOST, proxy_addr.to_string())
                        .header(TE, "trailers")
                        .body(CustomFramesBody::new(&[b"h1-req"], None))
                        .unwrap();

                    let res = sender.send_request(req).await.unwrap();
                    assert_eq!(res.status(), StatusCode::OK);
                    if forward_trailers {
                        assert!(!res.headers().contains_key(CONTENT_LENGTH));
                        assert_eq!(
                            res.headers().get(TRAILER),
                            Some(&HeaderValue::from_static("grpc-status, x-checksum"))
                        );
                    }
                    let (res_bytes, res_trailers) = collect_frames(res.into_body()).await;
                    assert_eq!(res_bytes, expected_body);
                    if forward_trailers {
                        assert_eq!(res_trailers.len(), 1);
                        assert_eq!(res_trailers[0].len(), 2);
                        assert_eq!(res_trailers[0]["grpc-status"], "0");
                        assert_eq!(res_trailers[0]["x-checksum"], "h2-to-h1-ok");
                    } else {
                        assert!(res_trailers.is_empty());
                    }
                }
            }
        })
        .await
        .expect("HTTP/2-to-HTTP/1.1 undeclared trailer downgrade test timed out");
    }

    #[tokio::test]
    async fn hyper_client_http2_downstream_to_http1_upstream_downgrade_delivers_undeclared_request_trailers()
     {
        use hyper_util::rt::TokioExecutor;

        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream_addr = upstream_listener.local_addr().unwrap();

            // Upstream speaks strictly HTTP/1.1!
            let _upstream_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = upstream_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let (parts, body) = req.into_parts();
                                assert_eq!(
                                    parts.headers.get(TRAILER),
                                    Some(&HeaderValue::from_static("x-checksum"))
                                );
                                assert!(!parts.headers.contains_key(CONTENT_LENGTH));
                                let (req_bytes, req_trailers) = collect_frames(body).await;
                                assert_eq!(req_bytes, b"h2-downstream-req");
                                assert_eq!(req_trailers.len(), 1);
                                assert_eq!(req_trailers[0].len(), 1);
                                assert_eq!(req_trailers[0]["x-checksum"], "h2-req-downgraded");
                                Ok::<_, Infallible>(hyper::Response::new(CustomFramesBody::new(
                                    &[b"h1-upstream-ok"],
                                    None,
                                )))
                            },
                        );
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            }));

            let proxy =
                Proxy::use_hyper_client(format!("http://{upstream_addr}")).forward_trailers(true);
            let service = Arc::new(Service::new(Router::with_path("{**rest}").goal(proxy)));

            let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = proxy_listener.local_addr().unwrap();
            let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = proxy_listener.accept().await else {
                        break;
                    };
                    let service = Arc::clone(&service);
                    let hyper_svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let service = Arc::clone(&service);
                            async move {
                                let salvo_req =
                                    Request::from_hyper(req, salvo_core::http::uri::Scheme::HTTP);
                                let mut salvo_res = service.handle(salvo_req).await;
                                let mut builder = hyper::Response::builder()
                                    .status(salvo_res.status_code.unwrap_or(StatusCode::OK));
                                if let Some(headers) = builder.headers_mut() {
                                    *headers = std::mem::take(salvo_res.headers_mut());
                                }
                                Ok::<_, Infallible>(builder.body(salvo_res.take_body()).unwrap())
                            }
                        },
                    );
                    tokio::spawn(async move {
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), hyper_svc)
                            .await;
                    });
                }
            }));

            // Downstream connects over HTTP/2 and sends undeclared request trailers!
            let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
            let (mut sender, conn) =
                hyper::client::conn::http2::handshake::<_, _, CustomFramesBody>(
                    TokioExecutor::new(),
                    TokioIo::new(tcp),
                )
                .await
                .unwrap();
            let _conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn.await;
            }));

            let mut req_trailers = HeaderMap::new();
            req_trailers.insert("x-checksum", HeaderValue::from_static("h2-req-downgraded"));
            req_trailers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer smuggled"));

            let req = hyper::Request::builder()
                .method("POST")
                .uri(format!("http://{proxy_addr}/upload"))
                .header(TE, "trailers")
                .body(CustomFramesBody::new(
                    &[b"h2-downstream-req"],
                    Some(req_trailers),
                ))
                .unwrap();

            let res = sender.send_request(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let (res_bytes, _) = collect_frames(res.into_body()).await;
            assert_eq!(res_bytes, b"h1-upstream-ok");
        })
        .await
        .expect("HTTP/2-to-HTTP/1.1 undeclared request trailer downgrade test timed out");
    }

    struct ChannelFramesBody {
        rx: tokio::sync::mpsc::Receiver<Result<Frame<Bytes>, BoxedError>>,
    }

    impl Body for ChannelFramesBody {
        type Data = Bytes;
        type Error = BoxedError;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            self.rx.poll_recv(cx)
        }
    }

    #[tokio::test]
    async fn hyper_client_http2_interactive_bidi_stream_makes_live_progress_and_forwards_trailers()
    {
        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::client::legacy::connect::HttpConnector;
        use hyper_util::rt::TokioExecutor;

        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream_addr = upstream_listener.local_addr().unwrap();

            let _upstream_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = upstream_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let (_parts, mut req_body) = req.into_parts();
                                let (res_tx, res_rx) = tokio::sync::mpsc::channel(8);

                                tokio::spawn(async move {
                                    // 1. Read client's initial small message while request stream
                                    //    remains open, and reply immediately before client sends
                                    //    more.
                                    let first = std::future::poll_fn(|cx| {
                                        Pin::new(&mut req_body).poll_frame(cx)
                                    })
                                    .await
                                    .unwrap()
                                    .unwrap()
                                    .into_data()
                                    .unwrap();
                                    assert_eq!(&first[..], b"ping-1");

                                    res_tx
                                        .send(Ok(Frame::data(Bytes::from_static(b"pong-1"))))
                                        .await
                                        .unwrap();

                                    // 2. Wait for client's follow-up message (sent only after
                                    //    client receives `pong-1`) plus request trailers.
                                    let (rest_bytes, req_trailers) = collect_frames(req_body).await;
                                    assert_eq!(rest_bytes, b"ping-2");
                                    assert_eq!(req_trailers.len(), 1);
                                    assert_eq!(req_trailers[0].len(), 1);
                                    assert_eq!(req_trailers[0]["x-client-seq"], "2");

                                    res_tx
                                        .send(Ok(Frame::data(Bytes::from_static(b"pong-2"))))
                                        .await
                                        .unwrap();
                                    let mut trailers = HeaderMap::new();
                                    trailers.insert("grpc-status", HeaderValue::from_static("0"));
                                    trailers.insert("x-server-seq", HeaderValue::from_static("2"));
                                    trailers.insert(
                                        SET_COOKIE,
                                        HeaderValue::from_static("sid=smuggled"),
                                    );
                                    res_tx.send(Ok(Frame::trailers(trailers))).await.unwrap();
                                });

                                Ok::<_, Infallible>(
                                    hyper::Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/grpc")
                                        .body(ChannelFramesBody { rx: res_rx })
                                        .unwrap(),
                                )
                            },
                        );
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            }));

            let h2_only_client = HyperClient::new(
                HyperUtilClient::builder(TokioExecutor::new())
                    .http2_only(true)
                    .build(HttpConnector::new()),
            );
            let proxy = Proxy::new(format!("http://{upstream_addr}"), h2_only_client)
                .forward_trailers(true);
            let service = Arc::new(Service::new(Router::with_path("{**rest}").goal(proxy)));

            let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = proxy_listener.local_addr().unwrap();
            let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = proxy_listener.accept().await else {
                        break;
                    };
                    let service = Arc::clone(&service);
                    let hyper_svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let service = Arc::clone(&service);
                            async move {
                                let salvo_req =
                                    Request::from_hyper(req, salvo_core::http::uri::Scheme::HTTP);
                                let mut salvo_res = service.handle(salvo_req).await;
                                let mut builder = hyper::Response::builder()
                                    .status(salvo_res.status_code.unwrap_or(StatusCode::OK));
                                if let Some(headers) = builder.headers_mut() {
                                    *headers = std::mem::take(salvo_res.headers_mut());
                                }
                                Ok::<_, Infallible>(builder.body(salvo_res.take_body()).unwrap())
                            }
                        },
                    );
                    tokio::spawn(async move {
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), hyper_svc)
                            .await;
                    });
                }
            }));

            let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
            let (mut sender, conn) =
                hyper::client::conn::http2::handshake::<_, _, ChannelFramesBody>(
                    TokioExecutor::new(),
                    TokioIo::new(tcp),
                )
                .await
                .unwrap();
            let _conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn.await;
            }));

            let (req_tx, req_rx) = tokio::sync::mpsc::channel(8);
            req_tx
                .send(Ok(Frame::data(Bytes::from_static(b"ping-1"))))
                .await
                .unwrap();

            let req = hyper::Request::builder()
                .method("POST")
                .uri(format!("http://{proxy_addr}/chat.Svc/Bidi"))
                .header("content-type", "application/grpc")
                .header(TE, "trailers")
                .body(ChannelFramesBody { rx: req_rx })
                .unwrap();

            // Must receive response headers and `pong-1` BEFORE sending `ping-2` or closing
            // `req_tx`!
            let res = sender.send_request(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let mut res_body = res.into_body();
            let first_reply = std::future::poll_fn(|cx| Pin::new(&mut res_body).poll_frame(cx))
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap();
            assert_eq!(&first_reply[..], b"pong-1");

            // Now send follow-up message and request trailers, then close `req_tx`.
            req_tx
                .send(Ok(Frame::data(Bytes::from_static(b"ping-2"))))
                .await
                .unwrap();
            let mut client_trailers = HeaderMap::new();
            client_trailers.insert("x-client-seq", HeaderValue::from_static("2"));
            client_trailers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer smuggled"));
            req_tx
                .send(Ok(Frame::trailers(client_trailers)))
                .await
                .unwrap();
            drop(req_tx);

            let (rest_reply, res_trailers) = collect_frames(res_body).await;
            assert_eq!(rest_reply, b"pong-2");
            assert_eq!(res_trailers.len(), 1);
            assert_eq!(res_trailers[0].len(), 2);
            assert_eq!(res_trailers[0]["grpc-status"], "0");
            assert_eq!(res_trailers[0]["x-server-seq"], "2");
        })
        .await
        .expect("interactive HTTP/2 bidi stream deadlocked instead of making live progress");
    }

    #[tokio::test]
    async fn hyper_client_http2_to_http1_interactive_stream_flushes_headers_and_chunks_live() {
        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::client::legacy::connect::HttpConnector;
        use hyper_util::rt::TokioExecutor;

        tokio::time::timeout(Duration::from_secs(15), async {
            let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream_addr = upstream_listener.local_addr().unwrap();

            let (saw_chunk1_tx, saw_chunk1_rx) = tokio::sync::oneshot::channel::<()>();
            let saw_chunk1_rx = Arc::new(Mutex::new(Some(saw_chunk1_rx)));

            let _upstream_task = AbortOnDrop(tokio::spawn({
                let saw_chunk1_rx = Arc::clone(&saw_chunk1_rx);
                async move {
                    loop {
                        let Ok((stream, _)) = upstream_listener.accept().await else {
                            break;
                        };
                        let saw_chunk1_rx = Arc::clone(&saw_chunk1_rx);
                        tokio::spawn(async move {
                            let svc = hyper::service::service_fn(
                                move |req: hyper::Request<hyper::body::Incoming>| {
                                    let saw_chunk1_rx = Arc::clone(&saw_chunk1_rx);
                                    async move {
                                        let (_parts, body) = req.into_parts();
                                        let _ = collect_frames(body).await;
                                        let rx_gate =
                                            saw_chunk1_rx.lock().unwrap().take().unwrap();
                                        let (res_tx, res_rx) = tokio::sync::mpsc::channel(8);

                                        tokio::spawn(async move {
                                            // Emit a tiny first chunk (< 4 MiB) on a non-SSE stream
                                            // and block until the HTTP/1.1 downstream client proves
                                            // it received both response headers and `event-1`.
                                            res_tx
                                                .send(Ok(Frame::data(Bytes::from_static(
                                                    b"event-1\n",
                                                ))))
                                                .await
                                                .unwrap();
                                            rx_gate.await.unwrap();
                                            res_tx
                                                .send(Ok(Frame::data(Bytes::from_static(
                                                    b"event-2\n",
                                                ))))
                                                .await
                                                .unwrap();
                                            let mut trailers = HeaderMap::new();
                                            trailers.insert(
                                                "grpc-status",
                                                HeaderValue::from_static("0"),
                                            );
                                            trailers.insert(
                                                "grpc-message",
                                                HeaderValue::from_static("stream-ok"),
                                            );
                                            trailers.insert(
                                                SET_COOKIE,
                                                HeaderValue::from_static("sid=smuggled"),
                                            );
                                            res_tx
                                                .send(Ok(Frame::trailers(trailers)))
                                                .await
                                                .unwrap();
                                        });

                                        Ok::<_, Infallible>(
                                            hyper::Response::builder()
                                                .status(StatusCode::OK)
                                                .header("content-type", "application/grpc")
                                                .body(ChannelFramesBody { rx: res_rx })
                                                .unwrap(),
                                        )
                                    }
                                },
                            );
                            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                .serve_connection(TokioIo::new(stream), svc)
                                .await;
                        });
                    }
                }
            }));

            let h2_only_client = HyperClient::new(
                HyperUtilClient::builder(TokioExecutor::new())
                    .http2_only(true)
                    .build(HttpConnector::new()),
            );
            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let proxy_addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let proxy =
                Proxy::new(format!("http://{upstream_addr}"), h2_only_client).forward_trailers(true);
            let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                Server::new(acceptor)
                    .serve(Router::with_path("{**rest}").goal(proxy))
                    .await;
            }));

            let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(tcp))
                    .await
                    .unwrap();
            let _conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn.await;
            }));

            let req = hyper::Request::builder()
                .method("POST")
                .uri("/chat.Svc/ServerStream")
                .header(HOST, proxy_addr.to_string())
                .header(TE, "trailers")
                .body(CustomFramesBody::new(&[b"start"], None))
                .unwrap();

            let res = sender.send_request(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert!(!res.headers().contains_key(CONTENT_LENGTH));
            let mut res_body = res.into_body();
            let chunk1 = std::future::poll_fn(|cx| Pin::new(&mut res_body).poll_frame(cx))
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap();
            assert_eq!(&chunk1[..], b"event-1\n");

            // Unblock the upstream server only after the HTTP/1.1 client received `event-1\n`!
            saw_chunk1_tx.send(()).unwrap();

            let (rest_bytes, trailers) = collect_frames(res_body).await;
            assert_eq!(rest_bytes, b"event-2\n");
            assert_eq!(trailers.len(), 1);
            assert_eq!(trailers[0].len(), 2);
            assert_eq!(trailers[0]["grpc-status"], "0");
            assert_eq!(trailers[0]["grpc-message"], "stream-ok");
        })
        .await
        .expect("HTTP/2-to-HTTP/1.1 interactive stream withheld headers/chunks instead of streaming live");
    }

    #[tokio::test]
    async fn hyper_client_http2_to_http1_delayed_frames_and_partial_declarations_preserve_undeclared_trailers()
     {
        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::client::legacy::connect::HttpConnector;
        use hyper_util::rt::TokioExecutor;

        tokio::time::timeout(Duration::from_secs(15), async {
            // 1. HTTP/2 downstream -> HTTP/1.1 upstream with an explicit 80 ms gap between initial
            //    HEADERS and DATA + undeclared TRAILERS (reproducing Linux TCP Nagle + 40 ms
            //    `TCP_DELACK_MIN` delayed-ACK + CI runner scheduling jitter).
            let h1_upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let h1_upstream_addr = h1_upstream_listener.local_addr().unwrap();
            let _h1_upstream = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = h1_upstream_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let (parts, body) = req.into_parts();
                                assert_eq!(
                                    parts.headers.get(TRAILER),
                                    Some(&HeaderValue::from_static("x-declared, x-checksum"))
                                );
                                assert!(!parts.headers.contains_key(CONTENT_LENGTH));
                                let (bytes, trailers) = collect_frames(body).await;
                                assert_eq!(bytes, b"delayed-h2-req");
                                assert_eq!(trailers.len(), 1);
                                assert_eq!(trailers[0].len(), 2);
                                assert_eq!(trailers[0]["x-declared"], "yes");
                                assert_eq!(trailers[0]["x-checksum"], "delayed-req-ok");
                                Ok::<_, Infallible>(hyper::Response::new(CustomFramesBody::new(
                                    &[b"ok"],
                                    None,
                                )))
                            },
                        );
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            }));

            let req_proxy = Proxy::use_hyper_client(format!("http://{h1_upstream_addr}"))
                .forward_trailers(true);
            let req_service = Arc::new(Service::new(Router::with_path("{**rest}").goal(req_proxy)));
            let req_proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let req_proxy_addr = req_proxy_listener.local_addr().unwrap();
            let _req_proxy_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = req_proxy_listener.accept().await else {
                        break;
                    };
                    let service = Arc::clone(&req_service);
                    let hyper_svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let service = Arc::clone(&service);
                            async move {
                                let salvo_req =
                                    Request::from_hyper(req, salvo_core::http::uri::Scheme::HTTP);
                                let mut salvo_res = service.handle(salvo_req).await;
                                let mut builder = hyper::Response::builder()
                                    .status(salvo_res.status_code.unwrap_or(StatusCode::OK));
                                if let Some(headers) = builder.headers_mut() {
                                    *headers = std::mem::take(salvo_res.headers_mut());
                                }
                                Ok::<_, Infallible>(builder.body(salvo_res.take_body()).unwrap())
                            }
                        },
                    );
                    tokio::spawn(async move {
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), hyper_svc)
                            .await;
                    });
                }
            }));

            let tcp = tokio::net::TcpStream::connect(req_proxy_addr)
                .await
                .unwrap();
            let (mut h2_sender, h2_conn) = hyper::client::conn::http2::handshake::<
                _,
                _,
                ChannelFramesBody,
            >(TokioExecutor::new(), TokioIo::new(tcp))
            .await
            .unwrap();
            let _h2_conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = h2_conn.await;
            }));

            let (delayed_req_tx, delayed_req_rx) = tokio::sync::mpsc::channel(4);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                delayed_req_tx
                    .send(Ok(Frame::data(Bytes::from_static(b"delayed-h2-req"))))
                    .await
                    .unwrap();
                let mut trailers = HeaderMap::new();
                trailers.insert("x-declared", HeaderValue::from_static("yes"));
                trailers.insert("x-checksum", HeaderValue::from_static("delayed-req-ok"));
                trailers.insert(SET_COOKIE, HeaderValue::from_static("sid=smuggled"));
                delayed_req_tx
                    .send(Ok(Frame::trailers(trailers)))
                    .await
                    .unwrap();
            });

            let delayed_req = hyper::Request::builder()
                .method("POST")
                .uri(format!("http://{req_proxy_addr}/delayed-upload"))
                .header(TE, "trailers")
                .header(TRAILER, "x-declared")
                .body(ChannelFramesBody { rx: delayed_req_rx })
                .unwrap();
            let delayed_res = h2_sender.send_request(delayed_req).await.unwrap();
            assert_eq!(delayed_res.status(), StatusCode::OK);

            // 2. HTTP/2 upstream -> HTTP/1.1 downstream with an explicit 80 ms gap between initial
            //    200 OK HEADERS (declaring only `x-declared`) and DATA + undeclared `x-checksum`
            //    trailer.
            let h2_upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let h2_upstream_addr = h2_upstream_listener.local_addr().unwrap();
            let _h2_upstream = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = h2_upstream_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let (_parts, body) = req.into_parts();
                                let _ = collect_frames(body).await;
                                let (tx, rx) = tokio::sync::mpsc::channel(4);
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(80)).await;
                                    tx.send(Ok(Frame::data(Bytes::from_static(b"delayed-h2-res"))))
                                        .await
                                        .unwrap();
                                    let mut trailers = HeaderMap::new();
                                    trailers.insert("x-declared", HeaderValue::from_static("yes"));
                                    trailers.insert(
                                        "x-checksum",
                                        HeaderValue::from_static("delayed-res-ok"),
                                    );
                                    trailers.insert(
                                        AUTHORIZATION,
                                        HeaderValue::from_static("Bearer smuggled"),
                                    );
                                    tx.send(Ok(Frame::trailers(trailers))).await.unwrap();
                                });
                                Ok::<_, Infallible>(
                                    hyper::Response::builder()
                                        .status(StatusCode::OK)
                                        .header(TRAILER, "x-declared")
                                        .body(ChannelFramesBody { rx })
                                        .unwrap(),
                                )
                            },
                        );
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            }));

            let h2_only_client = HyperClient::new(
                HyperUtilClient::builder(TokioExecutor::new())
                    .http2_only(true)
                    .build(HttpConnector::new()),
            );
            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let res_proxy_addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let res_proxy = Proxy::new(format!("http://{h2_upstream_addr}"), h2_only_client)
                .forward_trailers(true);
            let _res_proxy_task = AbortOnDrop(tokio::spawn(async move {
                Server::new(acceptor)
                    .serve(Router::with_path("{**rest}").goal(res_proxy))
                    .await;
            }));

            let h1_tcp = tokio::net::TcpStream::connect(res_proxy_addr)
                .await
                .unwrap();
            let (mut h1_sender, h1_conn) =
                hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(h1_tcp))
                    .await
                    .unwrap();
            let _h1_conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = h1_conn.await;
            }));

            let h1_req = hyper::Request::builder()
                .method("GET")
                .uri("/delayed-download")
                .header(HOST, res_proxy_addr.to_string())
                .header(TE, "trailers")
                .body(CustomFramesBody::new(&[], None))
                .unwrap();
            let h1_res = h1_sender.send_request(h1_req).await.unwrap();
            assert_eq!(h1_res.status(), StatusCode::OK);
            assert_eq!(
                h1_res.headers().get(TRAILER),
                Some(&HeaderValue::from_static("x-declared, x-checksum"))
            );
            let (h1_bytes, h1_trailers) = collect_frames(h1_res.into_body()).await;
            assert_eq!(h1_bytes, b"delayed-h2-res");
            assert_eq!(h1_trailers.len(), 1);
            assert_eq!(h1_trailers[0].len(), 2);
            assert_eq!(h1_trailers[0]["x-declared"], "yes");
            assert_eq!(h1_trailers[0]["x-checksum"], "delayed-res-ok");
        })
        .await
        .expect("delayed HTTP/2-to-HTTP/1.1 trailer downgrade test timed out");
    }

    #[tokio::test]
    async fn hyper_client_preserves_get_request_bodies_and_emits_rfc9112_connection_te() {
        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::rt::TokioExecutor;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn raw_http1_roundtrip(
            enable_trailers: bool,
            use_custom_client: bool,
            method: &str,
        ) -> (HeaderMap, Vec<u8>) {
            let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream_addr = upstream.local_addr().unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(2);
            let _upstream_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((io, _)) = upstream.accept().await else {
                        break;
                    };
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| {
                                let tx = tx.clone();
                                async move {
                                    let (parts, body) = req.into_parts();
                                    let (buf, _) = collect_frames(body).await;
                                    tx.send((parts.headers, buf)).await.unwrap();
                                    Ok::<_, Infallible>(
                                        hyper::Response::builder()
                                            .status(StatusCode::OK)
                                            .header(CONTENT_LENGTH, "2")
                                            .body(ResBody::Once(Bytes::from_static(b"ok")))
                                            .unwrap(),
                                    )
                                }
                            },
                        );
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(io), svc)
                            .await;
                    });
                }
            }));

            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let router = if use_custom_client {
                let custom =
                    HyperClient::new(HyperUtilClient::builder(TokioExecutor::new()).build_http());
                Router::with_path("{**rest}").goal(
                    Proxy::new(format!("http://{upstream_addr}"), custom)
                        .forward_trailers(enable_trailers),
                )
            } else {
                Router::with_path("{**rest}").goal(
                    Proxy::use_hyper_client(format!("http://{upstream_addr}"))
                        .forward_trailers(enable_trailers),
                )
            };
            let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                Server::new(acceptor).serve(router).await;
            }));

            let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let extra = if method == "GET" {
                "Connection: close"
            } else {
                "Connection: TE, close\r\nTE: trailers"
            };
            let raw_req = format!(
                "{method} /search HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 5\r\n{extra}\r\n\r\nhello"
            );
            tcp.write_all(raw_req.as_bytes()).await.unwrap();
            let mut res_buf = vec![0u8; 1024];
            let read_n = tcp.read(&mut res_buf).await.unwrap();
            let res_str = String::from_utf8_lossy(&res_buf[..read_n]);
            assert!(
                res_str.starts_with("HTTP/1.1 200 OK\r\n"),
                "unexpected status line: {res_str}"
            );
            assert!(
                res_str.to_ascii_lowercase().contains("content-length: 2"),
                "fixed-length HTTP/1.1 upstream response should preserve Content-Length: {res_str}"
            );
            rx.recv().await.unwrap()
        }

        tokio::time::timeout(Duration::from_secs(15), async {
            // 1. Fixed-length HTTP/1.1 GET body must be preserved whether `forward_trailers` is
            //    disabled or enabled.
            for enable in [false, true] {
                let (headers, body) = raw_http1_roundtrip(enable, false, "GET").await;
                assert_eq!(
                    body, b"hello",
                    "GET body lost with forward_trailers={enable}"
                );
                assert_eq!(
                    headers.get(CONTENT_LENGTH),
                    Some(&HeaderValue::from_static("5"))
                );
                assert!(!headers.contains_key(TRANSFER_ENCODING));
            }

            // 2. Forwarding `TE: trailers` over HTTP/1.1 must include `Connection: TE` (RFC 9112
            //    §7.4) on both the default client and a custom `HyperClient::new(...)`.
            for use_custom in [false, true] {
                let (headers, body) = raw_http1_roundtrip(true, use_custom, "POST").await;
                assert_eq!(body, b"hello");
                assert_eq!(headers.get(TE), Some(&HeaderValue::from_static("trailers")));
                assert!(
                    headers.get_all(CONNECTION).iter().any(|v| {
                        v.to_str().is_ok_and(|s| {
                            s.split(',')
                                .any(|tok| tok.trim().eq_ignore_ascii_case("te"))
                        })
                    }),
                    "missing Connection: TE (use_custom={use_custom}): {headers:?}"
                );
            }

            // 3. Chunked / HTTP/2 GET requests carrying trailers must explicitly use chunked
            //    transfer-coding on HTTP/1.1 upstreams so neither the GET body nor its trailers are
            //    dropped.
            let h1_upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let h1_upstream_addr = h1_upstream.local_addr().unwrap();
            let _h1_upstream_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((io, _)) = h1_upstream.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                assert_eq!(req.method(), hyper::Method::GET);
                                let (parts, body) = req.into_parts();
                                let expect_trailers = parts.uri.path() == "/with-trailers";
                                let (bytes, trailers) = collect_frames(body).await;
                                assert_eq!(bytes, b"hello");
                                if expect_trailers {
                                    assert_eq!(
                                        parts.headers.get(TRAILER),
                                        Some(&HeaderValue::from_static("x-checksum"))
                                    );
                                    assert_eq!(trailers.len(), 1);
                                    assert_eq!(trailers[0]["x-checksum"], "get-trailer-ok");
                                } else {
                                    assert_eq!(
                                        parts.headers.get(CONTENT_LENGTH),
                                        Some(&HeaderValue::from_static("5"))
                                    );
                                    assert!(trailers.is_empty());
                                }
                                Ok::<_, Infallible>(hyper::Response::new(ResBody::Once(
                                    Bytes::from_static(b"done"),
                                )))
                            },
                        );
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(io), svc)
                            .await;
                    });
                }
            }));

            let proxy = Proxy::use_hyper_client(format!("http://{h1_upstream_addr}"))
                .forward_trailers(true);
            let service = Arc::new(Service::new(Router::with_path("{**rest}").goal(proxy)));
            let h2_proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let h2_proxy_addr = h2_proxy_listener.local_addr().unwrap();
            let _h2_proxy_task = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = h2_proxy_listener.accept().await else {
                        break;
                    };
                    let service = Arc::clone(&service);
                    let hyper_svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let service = Arc::clone(&service);
                            async move {
                                let salvo_req =
                                    Request::from_hyper(req, salvo_core::http::uri::Scheme::HTTP);
                                let mut salvo_res = service.handle(salvo_req).await;
                                let mut builder = hyper::Response::builder()
                                    .status(salvo_res.status_code.unwrap_or(StatusCode::OK));
                                if let Some(headers) = builder.headers_mut() {
                                    *headers = std::mem::take(salvo_res.headers_mut());
                                }
                                Ok::<_, Infallible>(builder.body(salvo_res.take_body()).unwrap())
                            }
                        },
                    );
                    tokio::spawn(async move {
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), hyper_svc)
                            .await;
                    });
                }
            }));

            let tcp = tokio::net::TcpStream::connect(h2_proxy_addr).await.unwrap();
            let (mut h2_sender, h2_conn) = hyper::client::conn::http2::handshake::<
                _,
                _,
                CustomFramesBody,
            >(TokioExecutor::new(), TokioIo::new(tcp))
            .await
            .unwrap();
            let _h2_conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = h2_conn.await;
            }));

            // 3a. HTTP/2 GET with body and undeclared trailer -> HTTP/1.1 chunked GET with trailer
            let mut get_trailers = HeaderMap::new();
            get_trailers.insert("x-checksum", HeaderValue::from_static("get-trailer-ok"));
            let res_with_trailers = h2_sender
                .send_request(
                    hyper::Request::builder()
                        .method("GET")
                        .uri(format!("http://{h2_proxy_addr}/with-trailers"))
                        .body(CustomFramesBody::new(&[b"hello"], Some(get_trailers)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res_with_trailers.status(), StatusCode::OK);

            // 3b. HTTP/2 GET with body and no trailers -> HTTP/1.1 fixed Content-Length GET
            let res_no_trailers = h2_sender
                .send_request(
                    hyper::Request::builder()
                        .method("GET")
                        .uri(format!("http://{h2_proxy_addr}/without-trailers"))
                        .body(CustomFramesBody::new(&[b"hello"], None))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res_no_trailers.status(), StatusCode::OK);
        })
        .await
        .expect("GET body & Connection: TE regression test timed out");
    }

    #[tokio::test]
    async fn hyper_client_adapts_live_when_upstream_switches_alpn_protocol_across_connections() {
        use std::io;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use hyper::{Uri, Version};
        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::client::legacy::connect::{Connected, Connection};
        use hyper_util::rt::TokioExecutor;
        use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

        struct AlpnIo(DuplexStream, bool);

        impl Connection for AlpnIo {
            fn connected(&self) -> Connected {
                if self.1 {
                    Connected::new().negotiated_h2()
                } else {
                    Connected::new()
                }
            }
        }

        impl AsyncRead for AlpnIo {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_read(cx, buf)
            }
        }

        impl AsyncWrite for AlpnIo {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.0).poll_write(cx, buf)
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_shutdown(cx)
            }
        }

        #[derive(Clone)]
        struct SwitchingConnector {
            counter: Arc<AtomicUsize>,
            first_h2: bool,
            switch: bool,
            tx: tokio::sync::mpsc::UnboundedSender<(Version, HeaderMap, Vec<u8>, HeaderMap)>,
        }

        impl tower::Service<Uri> for SwitchingConnector {
            type Response = TokioIo<AlpnIo>;
            type Error = io::Error;
            type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

            fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _uri: Uri) -> Self::Future {
                let use_h2 = if self.counter.fetch_add(1, Ordering::SeqCst) == 0 || !self.switch {
                    self.first_h2
                } else {
                    !self.first_h2
                };
                let (client, server) = tokio::io::duplex(65536);
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let tx = tx.clone();
                            async move {
                                let (parts, body) = req.into_parts();
                                let (buf, trailer_list) = collect_frames(body).await;
                                let trailers = trailer_list.into_iter().next().unwrap_or_default();
                                let _ = tx.send((parts.version, parts.headers, buf, trailers));
                                Ok::<_, Infallible>(hyper::Response::new(ResBody::None))
                            }
                        },
                    );
                    if use_h2 {
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(server), svc)
                            .await;
                    } else {
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(server), svc)
                            .await;
                    }
                });
                std::future::ready(Ok(TokioIo::new(AlpnIo(client, use_h2))))
            }
        }

        for (first_h2, switch) in [(false, false), (true, false), (false, true), (true, true)] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let connector = SwitchingConnector {
                counter: Arc::new(AtomicUsize::new(0)),
                first_h2,
                switch,
                tx,
            };
            let inner = HyperUtilClient::builder(TokioExecutor::new())
                .pool_max_idle_per_host(0)
                .build(connector);
            let proxy =
                Proxy::new("https://upstream.test", HyperClient::new(inner)).forward_trailers(true);
            let service = Service::new(Router::with_path("{**rest}").goal(proxy));

            let first_res = service
                .handle(TestClient::get("http://localhost/first").build())
                .await;
            assert_eq!(first_res.status_code, Some(StatusCode::OK));
            let (first_ver, ..) = rx.recv().await.unwrap();
            assert_eq!(
                first_ver,
                if first_h2 {
                    Version::HTTP_2
                } else {
                    Version::HTTP_11
                }
            );

            let mut second_req = TestClient::get("http://localhost/second")
                .add_header(TE, "trailers", true)
                .add_header(CONNECTION, "TE", true)
                .add_header(TRAILER, "x-checksum", true)
                .build();
            let mut req_trailers = HeaderMap::new();
            req_trailers.insert("x-checksum", HeaderValue::from_static("ok"));
            second_req.replace_body(ReqBody::Boxed {
                inner: Box::pin(CustomFramesBody::new(&[b"hello"], Some(req_trailers))),
                fuse_config: None,
            });

            let second_res = service.handle(second_req).await;
            assert_eq!(second_res.status_code, Some(StatusCode::OK));
            let (second_ver, headers, body, trailers) = rx.recv().await.unwrap();
            let expected_ver = if first_h2 ^ switch {
                Version::HTTP_2
            } else {
                Version::HTTP_11
            };
            assert_eq!(second_ver, expected_ver);
            assert_eq!(body, b"hello");
            assert_eq!(
                trailers.get("x-checksum"),
                Some(&HeaderValue::from_static("ok"))
            );
            assert_eq!(headers.get(TE), Some(&HeaderValue::from_static("trailers")));
            if second_ver == Version::HTTP_11 {
                assert!(
                    headers.get_all(CONNECTION).iter().any(|v| {
                        v.to_str().is_ok_and(|s| {
                            s.split(',')
                                .any(|tok| tok.trim().eq_ignore_ascii_case("te"))
                        })
                    }),
                    "HTTP/1.1 hop after protocol switch must carry Connection: TE: {headers:?}"
                );
            } else {
                assert!(
                    !headers.contains_key(CONNECTION),
                    "HTTP/2 hop after protocol switch must not carry Connection: {headers:?}"
                );
                assert!(!headers.contains_key(TRANSFER_ENCODING));
            }
        }

        // Also verify `HyperClient::from_connector_with_builder` when connection #0 (the probe)
        // negotiates HTTP/1.1, is immediately dropped because `pool_max_idle_per_host(0)`, and
        // connection #1 (the fallback dial) switches to HTTP/2 (`h1_probe_h2_fallback`).
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let dial_counter = Arc::new(AtomicUsize::new(0));
        let connector = SwitchingConnector {
            counter: Arc::clone(&dial_counter),
            first_h2: false,
            switch: true,
            tx,
        };
        let mut builder = HyperUtilClient::builder(TokioExecutor::new());
        builder.pool_max_idle_per_host(0);
        let managed = HyperClient::from_connector_with_builder(connector, &builder);
        let proxy = Proxy::new("https://upstream.test", managed).forward_trailers(true);
        let service = Service::new(Router::with_path("{**rest}").goal(proxy));

        let mut req = TestClient::get("http://localhost/probe-then-switch")
            .add_header(TE, "trailers", true)
            .add_header(CONNECTION, "TE", true)
            .add_header(TRAILER, "x-checksum", true)
            .build();
        let mut req_trailers = HeaderMap::new();
        req_trailers.insert("x-checksum", HeaderValue::from_static("ok"));
        req.replace_body(ReqBody::Boxed {
            inner: Box::pin(CustomFramesBody::new(&[b"hello"], Some(req_trailers))),
            fuse_config: None,
        });
        let res = service.handle(req).await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(
            dial_counter.load(Ordering::SeqCst),
            2,
            "stashed HTTP/2 fallback socket must be consumed directly without a third dial"
        );
        let (ver, headers, body, trailers) = rx.recv().await.unwrap();
        assert_eq!(ver, Version::HTTP_2);
        assert_eq!(body, b"hello");
        assert_eq!(
            trailers.get("x-checksum"),
            Some(&HeaderValue::from_static("ok"))
        );
        assert_eq!(headers.get(TE), Some(&HeaderValue::from_static("trailers")));
        assert!(!headers.contains_key(CONNECTION));
        assert!(!headers.contains_key(TRANSFER_ENCODING));
    }

    #[tokio::test]
    async fn hyper_response_failure_never_replays_post_when_url_contains_unsupported_version_token()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::client::legacy::connect::HttpConnector;
        use hyper_util::rt::TokioExecutor;

        for payload in [&b"hello"[..], &b""[..]] {
            for path in ["regular", "UserUnsupportedVersion"] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let count = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&count);
                let _task = AbortOnDrop(tokio::spawn(async move {
                    while let Ok((socket, _)) = listener.accept().await {
                        let seen = Arc::clone(&seen);
                        tokio::spawn(async move {
                            let svc = hyper::service::service_fn(
                                move |req: hyper::Request<hyper::body::Incoming>| {
                                    let seen = Arc::clone(&seen);
                                    async move {
                                        let (_, body) = req.into_parts();
                                        let (buf, _) = collect_frames(body).await;
                                        assert_eq!(buf, payload);
                                        let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                                        if n == 1 {
                                            return Err(std::io::Error::other(
                                                "mock upstream response failure",
                                            ));
                                        }
                                        Ok(hyper::Response::new(ResBody::None))
                                    }
                                },
                            );
                            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                .serve_connection(TokioIo::new(socket), svc)
                                .await;
                        });
                    }
                }));

                let inner = HyperUtilClient::builder(TokioExecutor::new())
                    .http2_only(true)
                    .build(HttpConnector::new());
                let proxy = Proxy::new(format!("http://{addr}"), HyperClient::new(inner))
                    .forward_trailers(true);
                let service = Service::new(Router::with_path("{**rest}").goal(proxy));

                let mut req = TestClient::post(format!("http://localhost/{path}"))
                    .add_header(TE, "trailers", true)
                    .add_header(CONNECTION, "TE", true)
                    .build();
                if !payload.is_empty() {
                    req.replace_body(ReqBody::Once(Bytes::from_static(payload)));
                }
                let res = service.handle(req).await;
                assert_eq!(res.status_code, Some(StatusCode::BAD_GATEWAY));
                assert_eq!(
                    count.load(Ordering::SeqCst),
                    1,
                    "POST to /{path} (len={}) must never be replayed after upstream failure",
                    payload.len()
                );
            }
        }
    }

    #[tokio::test]
    async fn hyper_client_filters_cache_control_trailers_and_honors_explicit_upstream_protocol() {
        use hyper_util::client::legacy::Client as HyperUtilClient;
        use hyper_util::client::legacy::connect::HttpConnector;
        use hyper_util::rt::TokioExecutor;
        use salvo_proxy::UpstreamProtocol;

        tokio::time::timeout(Duration::from_secs(15), async {
            // 1. HTTP/1.1 wire test: `Trailer: cache-control, x-checksum` + `{ cache-control:
            //    no-store, x-checksum: ok }`
            let h1_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let h1_addr = h1_listener.local_addr().unwrap();
            let _h1_upstream = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = h1_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let (parts, body) = req.into_parts();
                                assert_eq!(
                                    parts.headers.get(TRAILER),
                                    Some(&HeaderValue::from_static("x-checksum"))
                                );
                                let (bytes, trailers) = collect_frames(body).await;
                                assert_eq!(bytes, b"h1-cache-test");
                                assert_eq!(trailers.len(), 1);
                                assert_eq!(trailers[0].len(), 1);
                                assert_eq!(trailers[0]["x-checksum"], "ok");

                                let mut res_trailers = HeaderMap::new();
                                res_trailers
                                    .insert("cache-control", HeaderValue::from_static("no-store"));
                                res_trailers.insert("x-checksum", HeaderValue::from_static("ok"));
                                Ok::<_, Infallible>(
                                    hyper::Response::builder()
                                        .status(StatusCode::OK)
                                        .header(TRAILER, "cache-control, x-checksum")
                                        .body(CustomFramesBody::new(
                                            &[b"h1-reply"],
                                            Some(res_trailers),
                                        ))
                                        .unwrap(),
                                )
                            },
                        );
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            }));

            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let h1_proxy_addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let h1_client =
                HyperClient::new(HyperUtilClient::builder(TokioExecutor::new()).build_http())
                    .upstream_protocol(UpstreamProtocol::Http1);
            let h1_proxy =
                Proxy::new(format!("http://{h1_addr}"), h1_client).forward_trailers(true);
            let _h1_proxy_task = AbortOnDrop(tokio::spawn(async move {
                Server::new(acceptor)
                    .serve(Router::with_path("{**rest}").goal(h1_proxy))
                    .await;
            }));

            let tcp = tokio::net::TcpStream::connect(h1_proxy_addr).await.unwrap();
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(tcp))
                    .await
                    .unwrap();
            let _conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn.await;
            }));

            let mut req_trailers = HeaderMap::new();
            req_trailers.insert("cache-control", HeaderValue::from_static("no-store"));
            req_trailers.insert("x-checksum", HeaderValue::from_static("ok"));
            let req = hyper::Request::builder()
                .method("POST")
                .uri("/cache-h1")
                .header(HOST, h1_proxy_addr.to_string())
                .header(TE, "trailers")
                .header(TRAILER, "cache-control, x-checksum")
                .body(CustomFramesBody::new(
                    &[b"h1-cache-test"],
                    Some(req_trailers),
                ))
                .unwrap();
            let res = sender.send_request(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(
                res.headers().get(TRAILER),
                Some(&HeaderValue::from_static("x-checksum"))
            );
            let (res_bytes, res_trailers) = collect_frames(res.into_body()).await;
            assert_eq!(res_bytes, b"h1-reply");
            assert_eq!(res_trailers.len(), 1);
            assert_eq!(res_trailers[0].len(), 1);
            assert_eq!(res_trailers[0]["x-checksum"], "ok");

            // 2. Explicit `UpstreamProtocol::Http2` wire test: HTTP/1.1 downstream with
            //    `Connection: TE` and `Trailer: cache-control, x-checksum` -> HTTP/2 upstream
            //    without probing, stripping both `Connection` and `cache-control` in both
            //    directions.
            let h2_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let h2_addr = h2_listener.local_addr().unwrap();
            let _h2_upstream = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = h2_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let (parts, body) = req.into_parts();
                                assert_eq!(parts.version, hyper::Version::HTTP_2);
                                assert!(!parts.headers.contains_key(CONNECTION));
                                assert_eq!(
                                    parts.headers.get(TE),
                                    Some(&HeaderValue::from_static("trailers"))
                                );
                                assert_eq!(
                                    parts.headers.get(TRAILER),
                                    Some(&HeaderValue::from_static("x-checksum"))
                                );
                                let (bytes, trailers) = collect_frames(body).await;
                                assert_eq!(bytes, b"h2-cache-test");
                                assert_eq!(trailers.len(), 1);
                                assert_eq!(trailers[0].len(), 1);
                                assert_eq!(trailers[0]["x-checksum"], "ok");

                                let mut res_trailers = HeaderMap::new();
                                res_trailers
                                    .insert("cache-control", HeaderValue::from_static("no-store"));
                                res_trailers.insert("x-checksum", HeaderValue::from_static("ok"));
                                Ok::<_, Infallible>(
                                    hyper::Response::builder()
                                        .status(StatusCode::OK)
                                        .header(TRAILER, "cache-control, x-checksum")
                                        .body(CustomFramesBody::new(
                                            &[b"h2-reply"],
                                            Some(res_trailers),
                                        ))
                                        .unwrap(),
                                )
                            },
                        );
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            }));

            let h2_client = HyperClient::new(
                HyperUtilClient::builder(TokioExecutor::new())
                    .http2_only(true)
                    .build(HttpConnector::new()),
            )
            .upstream_protocol(UpstreamProtocol::Http2);
            let acceptor2 = TcpListener::new("127.0.0.1:0").bind().await;
            let h2_proxy_addr = acceptor2.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let h2_proxy =
                Proxy::new(format!("http://{h2_addr}"), h2_client).forward_trailers(true);
            let _h2_proxy_task = AbortOnDrop(tokio::spawn(async move {
                Server::new(acceptor2)
                    .serve(Router::with_path("{**rest}").goal(h2_proxy))
                    .await;
            }));

            let tcp2 = tokio::net::TcpStream::connect(h2_proxy_addr).await.unwrap();
            let (mut sender2, conn2) =
                hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(tcp2))
                    .await
                    .unwrap();
            let _conn2_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn2.await;
            }));

            let mut req2_trailers = HeaderMap::new();
            req2_trailers.insert("cache-control", HeaderValue::from_static("no-store"));
            req2_trailers.insert("x-checksum", HeaderValue::from_static("ok"));
            let req2 = hyper::Request::builder()
                .method("POST")
                .uri("/cache-h2")
                .header(HOST, h2_proxy_addr.to_string())
                .header(CONNECTION, "TE")
                .header(TE, "trailers")
                .header(TRAILER, "cache-control, x-checksum")
                .body(CustomFramesBody::new(
                    &[b"h2-cache-test"],
                    Some(req2_trailers),
                ))
                .unwrap();
            let res2 = sender2.send_request(req2).await.unwrap();
            assert_eq!(res2.status(), StatusCode::OK);
            assert_eq!(
                res2.headers().get(TRAILER),
                Some(&HeaderValue::from_static("x-checksum"))
            );
            let (res2_bytes, res2_trailers) = collect_frames(res2.into_body()).await;
            assert_eq!(res2_bytes, b"h2-reply");
            assert_eq!(res2_trailers.len(), 1);
            assert_eq!(res2_trailers[0].len(), 1);
            assert_eq!(res2_trailers[0]["x-checksum"], "ok");
        })
        .await
        .expect("HyperClient cache-control trailer filter test timed out");
    }
}

#[cfg(feature = "reqwest-client")]
mod reqwest_wire_tests {
    use std::time::Duration;

    use salvo_core::conn::{Acceptor, TcpListener};
    use salvo_core::rt::tokio::TokioIo;
    use salvo_proxy::ReqwestClient;

    use super::*;

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    async fn run_reqwest_http1_round_trip(forward_trailers: bool) {
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();

        let _upstream_task = AbortOnDrop(tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = upstream_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| async move {
                            let (parts, body) = req.into_parts();
                            let (req_bytes, req_trailers) = collect_frames(body).await;
                            assert_eq!(req_bytes, b"hello-reqwest-trailers");

                            if forward_trailers {
                                assert_eq!(
                                    parts.headers.get(TE),
                                    Some(&HeaderValue::from_static("trailers"))
                                );
                                assert!(
                                    parts.headers.get_all(CONNECTION).iter().any(|v| {
                                        v.to_str().is_ok_and(|s| {
                                            s.split(',')
                                                .any(|tok| tok.trim().eq_ignore_ascii_case("te"))
                                        })
                                    }),
                                    "RFC 9112 §7.4 requires Connection: TE when forwarding TE over HTTP/1.1"
                                );
                                assert_eq!(
                                    parts.headers.get(TRAILER),
                                    Some(&HeaderValue::from_static("x-checksum, grpc-status"))
                                );
                                assert!(!parts.headers.contains_key(CONTENT_LENGTH));
                                assert_eq!(req_trailers.len(), 1);
                                assert_eq!(req_trailers[0].len(), 2);
                                assert_eq!(req_trailers[0]["x-checksum"], "reqwest-req-ok");
                                assert_eq!(req_trailers[0]["grpc-status"], "0");
                            } else {
                                assert!(!parts.headers.contains_key(TE));
                                assert!(!parts.headers.contains_key(CONNECTION));
                                assert!(!parts.headers.contains_key(TRAILER));
                                assert!(req_trailers.is_empty());
                            }

                            let mut res_trailers = HeaderMap::new();
                            res_trailers.insert("grpc-status", HeaderValue::from_static("0"));
                            res_trailers
                                .insert("x-checksum", HeaderValue::from_static("reqwest-res-ok"));
                            res_trailers
                                .insert(SET_COOKIE, HeaderValue::from_static("evil=smuggled"));
                            res_trailers
                                .insert(AUTHORIZATION, HeaderValue::from_static("Bearer bad"));
                            res_trailers
                                .insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));

                            let body = CustomFramesBody::new(
                                &[b"reply-", b"reqwest-http1"],
                                Some(res_trailers),
                            );
                            Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::OK)
                                    .header(
                                        TRAILER,
                                        "grpc-status, x-checksum, Set-Cookie, Authorization, X-Forwarded-For",
                                    )
                                    .body(body)
                                    .unwrap(),
                            )
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        }));

        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let proxy_addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let reqwest_client = ReqwestClient::new(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        );
        let proxy = Proxy::new(format!("http://{upstream_addr}"), reqwest_client)
            .forward_trailers(forward_trailers);
        let _proxy_task = AbortOnDrop(tokio::spawn(async move {
            Server::new(acceptor)
                .serve(Router::with_path("{**rest}").goal(proxy))
                .await;
        }));

        let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(tcp))
                .await
                .unwrap();
        let _conn_task = AbortOnDrop(tokio::spawn(async move {
            let _ = conn.await;
        }));

        let mut req_trailers = HeaderMap::new();
        req_trailers.insert("x-checksum", HeaderValue::from_static("reqwest-req-ok"));
        req_trailers.insert("grpc-status", HeaderValue::from_static("0"));
        req_trailers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer smuggled"));
        req_trailers.insert(SET_COOKIE, HeaderValue::from_static("sid=bad"));
        req_trailers.insert(CONTENT_LENGTH, HeaderValue::from_static("99"));
        req_trailers.insert(HOST, HeaderValue::from_static("spoof.example"));
        req_trailers.insert("x-forwarded-for", HeaderValue::from_static("9.9.9.9"));
        req_trailers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));

        let outbound_req = hyper::Request::builder()
            .method("POST")
            .uri("/v1/upload")
            .header(HOST, proxy_addr.to_string())
            .header(TE, "trailers")
            .header(
                TRAILER,
                "x-checksum, Authorization, Set-Cookie, Content-Length, Host, X-Forwarded-For, Transfer-Encoding, grpc-status",
            )
            .body(CustomFramesBody::new(
                &[b"hello-", b"reqwest-trailers"],
                Some(req_trailers),
            ))
            .unwrap();

        let response = sender.send_request(outbound_req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        if forward_trailers {
            assert_eq!(
                response.headers().get(TRAILER),
                Some(&HeaderValue::from_static("grpc-status, x-checksum"))
            );
        } else {
            assert!(!response.headers().contains_key(TRAILER));
        }

        let (res_bytes, res_trailers) = collect_frames(response.into_body()).await;
        assert_eq!(res_bytes, b"reply-reqwest-http1");
        if forward_trailers {
            assert_eq!(res_trailers.len(), 1);
            assert_eq!(res_trailers[0].len(), 2);
            assert_eq!(res_trailers[0]["grpc-status"], "0");
            assert_eq!(res_trailers[0]["x-checksum"], "reqwest-res-ok");
        } else {
            assert!(res_trailers.is_empty());
        }
    }

    #[tokio::test]
    async fn reqwest_client_http1_trailers_respect_opt_in_and_sanitization() {
        tokio::time::timeout(Duration::from_secs(15), async {
            run_reqwest_http1_round_trip(false).await;
            run_reqwest_http1_round_trip(true).await;
        })
        .await
        .expect("ReqwestClient HTTP/1.1 trailer round-trip timed out");
    }

    #[tokio::test]
    async fn reqwest_client_preserves_get_request_bodies_and_fixed_http1_response_length() {
        use salvo_core::conn::Listener;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        tokio::time::timeout(Duration::from_secs(15), async {
            for enable_trailers in [false, true] {
                let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let upstream_addr = upstream.local_addr().unwrap();
                let (tx, mut rx) = tokio::sync::mpsc::channel(2);
                let _upstream_task = AbortOnDrop(tokio::spawn(async move {
                    loop {
                        let Ok((io, _)) = upstream.accept().await else {
                            break;
                        };
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            let svc = hyper::service::service_fn(
                                move |req: hyper::Request<hyper::body::Incoming>| {
                                    let tx = tx.clone();
                                    async move {
                                        let (parts, body) = req.into_parts();
                                        let (buf, _) = collect_frames(body).await;
                                        tx.send((parts.headers, buf)).await.unwrap();
                                        Ok::<_, Infallible>(
                                            hyper::Response::builder()
                                                .status(StatusCode::OK)
                                                .header(CONTENT_LENGTH, "5")
                                                .body(ResBody::Once(Bytes::from_static(b"world")))
                                                .unwrap(),
                                        )
                                    }
                                },
                            );
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(io), svc)
                                .await;
                        });
                    }
                }));

                let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
                let addr = acceptor.holdings()[0]
                    .local_addr
                    .clone()
                    .into_std()
                    .unwrap();
                let reqwest_client = ReqwestClient::new(
                    reqwest::Client::builder()
                        .no_proxy()
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .unwrap(),
                );
                let proxy = Proxy::new(format!("http://{upstream_addr}"), reqwest_client)
                    .forward_trailers(enable_trailers);
                let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                    Server::new(acceptor)
                        .serve(Router::with_path("{**rest}").goal(proxy))
                        .await;
                }));

                let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
                let raw_req = format!(
                    "GET /search HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                );
                tcp.write_all(raw_req.as_bytes()).await.unwrap();
                let mut res_buf = vec![0u8; 1024];
                let mut total = 0;
                loop {
                    let n = tcp.read(&mut res_buf[total..]).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    total += n;
                }
                let res_str = String::from_utf8_lossy(&res_buf[..total]);
                assert!(
                    res_str.to_ascii_lowercase().contains("content-length: 5"),
                    "ReqwestClient fixed-length HTTP/1.1 response must preserve Content-Length (enable={enable_trailers}): {res_str}"
                );
                assert!(res_str.ends_with("\r\n\r\nworld"), "unexpected response: {res_str}");

                let (headers, body) = rx.recv().await.unwrap();
                assert_eq!(body, b"hello");
                assert_eq!(
                    headers.get(CONTENT_LENGTH),
                    Some(&HeaderValue::from_static("5"))
                );
            }
        })
        .await
        .expect("ReqwestClient GET body & fixed-length HTTP/1.1 response test timed out");
    }

    #[tokio::test]
    async fn reqwest_response_failure_never_replays_post_when_url_contains_unsupported_version_token()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use salvo_core::rt::tokio::TokioExecutor;

        for payload in [&b"hello"[..], &b""[..]] {
            for path in ["regular", "UserUnsupportedVersion"] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let count = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&count);
                let _task = AbortOnDrop(tokio::spawn(async move {
                    while let Ok((socket, _)) = listener.accept().await {
                        let seen = Arc::clone(&seen);
                        tokio::spawn(async move {
                            let svc = hyper::service::service_fn(
                                move |req: hyper::Request<hyper::body::Incoming>| {
                                    let seen = Arc::clone(&seen);
                                    async move {
                                        let (_, body) = req.into_parts();
                                        let (buf, _) = collect_frames(body).await;
                                        assert_eq!(buf, payload);
                                        let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                                        if n == 1 {
                                            return Err(std::io::Error::other(
                                                "mock upstream response failure",
                                            ));
                                        }
                                        Ok(hyper::Response::new(ResBody::None))
                                    }
                                },
                            );
                            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                .serve_connection(TokioIo::new(socket), svc)
                                .await;
                        });
                    }
                }));

                let inner = reqwest::Client::builder()
                    .http2_prior_knowledge()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(4))
                    .build()
                    .unwrap();
                let proxy = Proxy::new(format!("http://{addr}"), ReqwestClient::new(inner))
                    .forward_trailers(true);
                let service = Service::new(Router::with_path("{**rest}").goal(proxy));

                let mut req = TestClient::post(format!("http://localhost/{path}"))
                    .add_header(TE, "trailers", true)
                    .add_header(CONNECTION, "TE", true)
                    .build();
                if !payload.is_empty() {
                    req.replace_body(ReqBody::Once(Bytes::from_static(payload)));
                }
                let res = service.handle(req).await;
                assert_eq!(res.status_code, Some(StatusCode::BAD_GATEWAY));
                assert_eq!(
                    count.load(Ordering::SeqCst),
                    1,
                    "ReqwestClient POST to /{path} (len={}) must never be replayed after upstream failure",
                    payload.len()
                );
            }
        }
    }

    #[tokio::test]
    async fn reqwest_client_filters_cache_control_trailers_and_honors_explicit_upstream_protocol() {
        use salvo_core::conn::Listener;
        use salvo_core::rt::tokio::TokioExecutor;
        use salvo_proxy::UpstreamProtocol;

        tokio::time::timeout(Duration::from_secs(15), async {
            let h2_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let h2_addr = h2_listener.local_addr().unwrap();
            let _h2_upstream = AbortOnDrop(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = h2_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let (parts, body) = req.into_parts();
                                assert_eq!(parts.version, hyper::Version::HTTP_2);
                                assert!(!parts.headers.contains_key(CONNECTION));
                                assert_eq!(
                                    parts.headers.get(TRAILER),
                                    Some(&HeaderValue::from_static("x-checksum"))
                                );
                                let (bytes, trailers) = collect_frames(body).await;
                                assert_eq!(bytes, b"reqwest-cache");
                                assert_eq!(trailers.len(), 1);
                                assert_eq!(trailers[0].len(), 1);
                                assert_eq!(trailers[0]["x-checksum"], "ok");

                                let mut res_trailers = HeaderMap::new();
                                res_trailers
                                    .insert("cache-control", HeaderValue::from_static("no-store"));
                                res_trailers.insert("x-checksum", HeaderValue::from_static("ok"));
                                Ok::<_, Infallible>(
                                    hyper::Response::builder()
                                        .status(StatusCode::OK)
                                        .header(TRAILER, "cache-control, x-checksum")
                                        .body(CustomFramesBody::new(
                                            &[b"reqwest-h2-reply"],
                                            Some(res_trailers),
                                        ))
                                        .unwrap(),
                                )
                            },
                        );
                        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            }));

            let inner = reqwest::Client::builder()
                .http2_prior_knowledge()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap();
            let client = ReqwestClient::new(inner).upstream_protocol(UpstreamProtocol::Http2);
            let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
            let proxy_addr = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let proxy = Proxy::new(format!("http://{h2_addr}"), client).forward_trailers(true);
            let _proxy_task = AbortOnDrop(tokio::spawn(async move {
                Server::new(acceptor)
                    .serve(Router::with_path("{**rest}").goal(proxy))
                    .await;
            }));

            let tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake::<_, CustomFramesBody>(TokioIo::new(tcp))
                    .await
                    .unwrap();
            let _conn_task = AbortOnDrop(tokio::spawn(async move {
                let _ = conn.await;
            }));

            let mut req_trailers = HeaderMap::new();
            req_trailers.insert("cache-control", HeaderValue::from_static("no-store"));
            req_trailers.insert("x-checksum", HeaderValue::from_static("ok"));
            let req = hyper::Request::builder()
                .method("POST")
                .uri("/reqwest-cache-h2")
                .header(HOST, proxy_addr.to_string())
                .header(CONNECTION, "TE")
                .header(TE, "trailers")
                .header(TRAILER, "cache-control, x-checksum")
                .body(CustomFramesBody::new(
                    &[b"reqwest-cache"],
                    Some(req_trailers),
                ))
                .unwrap();
            let res = sender.send_request(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(
                res.headers().get(TRAILER),
                Some(&HeaderValue::from_static("x-checksum"))
            );
            let (res_bytes, res_trailers) = collect_frames(res.into_body()).await;
            assert_eq!(res_bytes, b"reqwest-h2-reply");
            assert_eq!(res_trailers.len(), 1);
            assert_eq!(res_trailers[0].len(), 1);
            assert_eq!(res_trailers[0]["x-checksum"], "ok");
        })
        .await
        .expect("ReqwestClient cache-control trailer filter test timed out");
    }
}
