#![allow(missing_docs)]
//! Benchmarks for `Request` deserialization extractors and multipart form parsing.
//!
//! Covers per-request query parsing (`Request::parse_queries`), URL-encoded form
//! parsing (`Request::parse_form`), JSON body deserialization (`Request::parse_json`),
//! `Extractible` multi-source extraction (`Request::extract` across path params,
//! queries, headers, and JSON body), and `multipart/form-data` parsing
//! (`Request::form_data`, including buffered, chunk-streamed, and mixed file parts).
//!
//! Run with `cargo bench -p salvo_core --bench extractors_and_multipart`.

use std::collections::BTreeMap;
use std::hint::black_box;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
#[cfg(feature = "multipart")]
use http_body_util::StreamBody;
#[cfg(feature = "multipart")]
use salvo_core::BoxedError;
use salvo_core::http::Method;
#[cfg(feature = "multipart")]
use salvo_core::http::body::Frame;
use salvo_core::http::body::ReqBody;
use salvo_core::http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use salvo_core::http::uri::Uri;
use salvo_core::prelude::*;
use serde::Deserialize;

#[derive(Debug, Deserialize, PartialEq)]
struct SearchQuery {
    page: u32,
    per_page: u32,
    sort: String,
    include_archived: bool,
    min_score: Option<u64>,
    tag: Vec<String>,
    q: String,
}

#[derive(Debug, Deserialize, PartialEq)]
struct ProfileForm {
    username: String,
    display_name: String,
    email: String,
    age: u16,
    newsletter: bool,
    role: Vec<String>,
    bio: String,
}

#[derive(Debug, Deserialize, PartialEq)]
struct LineItem {
    sku: String,
    quantity: u32,
    unit_cents: u64,
    taxable: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
struct ShippingAddress {
    recipient: String,
    line1: String,
    line2: Option<String>,
    city: String,
    postal_code: String,
    country: String,
}

#[derive(Debug, Deserialize, PartialEq)]
struct OrderPayload {
    external_ref: String,
    currency: String,
    expedited: bool,
    shipping: ShippingAddress,
    items: Vec<LineItem>,
    labels: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Extractible, PartialEq)]
#[salvo(extract(default_source(from = "body")))]
struct AuditContext {
    #[salvo(extract(source(from = "query")))]
    dry_run: bool,
    #[salvo(extract(source(from = "query")))]
    expected_version: u32,
    #[salvo(extract(source(from = "header")))]
    #[serde(rename = "x-request-id")]
    request_id: String,
    actor: String,
}

#[derive(Debug, Deserialize, Extractible, PartialEq)]
#[salvo(extract(default_source(from = "body")))]
struct MultiSourceOrderUpdate {
    #[salvo(extract(source(from = "param")))]
    tenant_id: String,
    #[salvo(extract(source(from = "param")))]
    order_id: u64,
    note: String,
    items: Vec<LineItem>,
    #[salvo(extract(flatten))]
    audit: AuditContext,
}

fn build_post_request(uri: Uri, content_type: HeaderValue, body: ReqBody) -> Request {
    let mut req = Request::new();
    *req.method_mut() = Method::POST;
    req.set_uri(uri);
    req.headers_mut().insert(CONTENT_TYPE, content_type);
    let _ = req.replace_body(body);
    req
}

fn bench_parse_queries(c: &mut Criterion) {
    let uri: Uri = "http://t.dev/api/search?page=3&per_page=50&sort=updated_desc&include_archived=false&min_score=100&tag=rust&tag=salvo&tag=http&tag=async&q=high+throughput%20extractors"
        .parse()
        .expect("valid query benchmark uri");

    c.bench_function("extract/parse_queries", |b| {
        b.iter(|| {
            let mut req = Request::new();
            req.set_uri(black_box(uri.clone()));
            let parsed: SearchQuery = req.parse_queries().expect("parse query parameters");
            assert_eq!(parsed.page, 3);
            assert_eq!(parsed.tag.len(), 4);
            black_box(parsed);
        });
    });
}

fn bench_parse_form_urlencoded(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build runtime");
    let uri: Uri = "http://t.dev/profile".parse().expect("valid form uri");
    let content_type = HeaderValue::from_static("application/x-www-form-urlencoded");
    let payload = Bytes::from_static(
        b"username=alice_dev&display_name=Alice%20Example&email=alice%40example.com&age=31&newsletter=true&role=maintainer&role=reviewer&role=ops&bio=Building+async+HTTP+services+in+Rust",
    );

    c.bench_function("extract/parse_form_urlencoded", |b| {
        b.iter(|| {
            let mut req = build_post_request(
                uri.clone(),
                content_type.clone(),
                ReqBody::Once(black_box(payload.clone())),
            );
            let parsed: ProfileForm = rt
                .block_on(req.parse_form())
                .expect("parse urlencoded form");
            assert_eq!(parsed.age, 31);
            assert_eq!(parsed.role.len(), 3);
            black_box(parsed);
        });
    });
}

fn sample_order_json_bytes() -> Bytes {
    let mut items = String::new();
    for idx in 0..8 {
        if idx > 0 {
            items.push(',');
        }
        items.push_str(&format!(
            r#"{{"sku":"SKU-{idx:04}","quantity":{},"unit_cents":{},"taxable":{}}}"#,
            idx + 1,
            1250 + idx * 500,
            idx % 2 == 0,
        ));
    }
    Bytes::from(format!(
        r#"{{
            "external_ref":"ORD-2026-009841",
            "currency":"USD",
            "expedited":true,
            "shipping":{{
                "recipient":"Jordan Rivera",
                "line1":"742 Evergreen Terrace",
                "line2":"Suite 400",
                "city":"Springfield",
                "postal_code":"97477",
                "country":"US"
            }},
            "items":[{items}],
            "labels":{{"channel":"web","region":"us-west","tier":"priority","campaign":"q4"}}
        }}"#
    ))
}

fn bench_parse_json(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build runtime");
    let uri: Uri = "http://t.dev/api/orders".parse().expect("valid json uri");
    let content_type = HeaderValue::from_static("application/json");
    let payload = sample_order_json_bytes();

    c.bench_function("extract/parse_json", |b| {
        b.iter(|| {
            let mut req = build_post_request(
                uri.clone(),
                content_type.clone(),
                ReqBody::Once(black_box(payload.clone())),
            );
            let parsed: OrderPayload = rt.block_on(req.parse_json()).expect("parse json payload");
            assert_eq!(parsed.items.len(), 8);
            black_box(parsed);
        });
    });
}

fn bench_extractible_multi_source(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build runtime");
    let uri: Uri = "http://t.dev/api/tenants/acme/orders/4242?dry_run=true&expected_version=7"
        .parse()
        .expect("valid extractible uri");
    let content_type = HeaderValue::from_static("application/json");
    let req_id_name = HeaderName::from_static("x-request-id");
    let req_id_value = HeaderValue::from_static("req-01941234-89ab-7cde-9012-3456789abcde");
    let payload = Bytes::from_static(
        br#"{
            "actor":"service-account@acme.example",
            "note":"Rebalance line item quantities",
            "items":[
                {"sku":"SKU-0001","quantity":2,"unit_cents":1999,"taxable":true},
                {"sku":"SKU-0002","quantity":5,"unit_cents":850,"taxable":false},
                {"sku":"SKU-0003","quantity":1,"unit_cents":14900,"taxable":true},
                {"sku":"SKU-0004","quantity":3,"unit_cents":3200,"taxable":true}
            ]
        }"#,
    );

    c.bench_function("extract/extractible_multi_source", |b| {
        b.iter(|| {
            let mut req = build_post_request(
                uri.clone(),
                content_type.clone(),
                ReqBody::Once(black_box(payload.clone())),
            );
            req.headers_mut()
                .insert(req_id_name.clone(), req_id_value.clone());
            req.params_mut().insert("tenant_id", "acme".to_owned());
            req.params_mut().insert("order_id", "4242".to_owned());
            let mut depot = Depot::new();
            let extracted: MultiSourceOrderUpdate = rt
                .block_on(req.extract(&mut depot))
                .expect("extract multi-source request");
            assert_eq!(extracted.order_id, 4242);
            assert!(extracted.audit.dry_run);
            assert_eq!(extracted.items.len(), 4);
            black_box(extracted);
        });
    });
}

#[cfg(feature = "multipart")]
fn build_multipart_fields_body(boundary: &str, field_count: usize) -> Bytes {
    let mut body = Vec::with_capacity(field_count * 128);
    for idx in 0..field_count {
        let name = if idx % 6 == 5 {
            "tag".to_owned()
        } else {
            format!("field_{idx:02}")
        };
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(format!("value-{idx:02}-payload-segment\r\n").as_bytes());
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Bytes::from(body)
}

#[cfg(feature = "multipart")]
fn build_multipart_mixed_body(boundary: &str, field_count: usize, file_bytes: usize) -> Bytes {
    let mut body = Vec::with_capacity(field_count * 128 + file_bytes + 256);
    for idx in 0..field_count {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"meta_{idx}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(format!("metadata-value-{idx}\r\n").as_bytes());
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"attachment\"; filename=\"report.bin\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
    body.extend(std::iter::repeat_n(b'x', file_bytes));
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Bytes::from(body)
}

#[cfg(feature = "multipart")]
fn bench_multipart_form_data(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let uri: Uri = "http://t.dev/upload".parse().expect("valid upload uri");
    let boundary = "salvo-bench-boundary-9f3a7c1e";
    let content_type = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
        .expect("valid multipart content-type");

    let small_fields = build_multipart_fields_body(boundary, 4);
    c.bench_function("multipart/fields_4_once", |b| {
        b.iter(|| {
            let mut req = build_post_request(
                uri.clone(),
                content_type.clone(),
                ReqBody::Once(black_box(small_fields.clone())),
            );
            let form = rt.block_on(req.form_data()).expect("parse 4-field form");
            assert_eq!(form.fields.len(), 4);
            black_box(form);
        });
    });

    let many_fields = build_multipart_fields_body(boundary, 24);
    c.bench_function("multipart/fields_24_once", |b| {
        b.iter(|| {
            let mut req = build_post_request(
                uri.clone(),
                content_type.clone(),
                ReqBody::Once(black_box(many_fields.clone())),
            );
            let form = rt.block_on(req.form_data()).expect("parse 24-field form");
            assert_eq!(form.fields.get_vec("tag").map_or(0, std::vec::Vec::len), 4);
            black_box(form);
        });
    });

    let stream_source = build_multipart_fields_body(boundary, 16);
    let stream_chunks: Vec<Bytes> = (0..stream_source.len())
        .step_by(64)
        .map(|start| stream_source.slice(start..(start + 64).min(stream_source.len())))
        .collect();
    c.bench_function("multipart/fields_16_chunked_64b", |b| {
        b.iter(|| {
            let frames = stream_chunks
                .clone()
                .into_iter()
                .map(|chunk| Ok::<_, BoxedError>(Frame::data(chunk)));
            let body = ReqBody::Boxed {
                inner: Box::pin(StreamBody::new(futures_util::stream::iter(frames))),
                fuse_config: None,
            };
            let mut req = build_post_request(uri.clone(), content_type.clone(), body);
            let form = rt
                .block_on(req.form_data())
                .expect("parse chunked multipart form");
            assert_eq!(
                form.fields.get("field_00").map(String::as_str),
                Some("value-00-payload-segment")
            );
            black_box(form);
        });
    });

    let mixed_body = build_multipart_mixed_body(boundary, 8, 4096);
    let mut group = c.benchmark_group("multipart/mixed_with_file");
    group.sample_size(20);
    group.bench_function("fields_8_file_4k", |b| {
        b.iter(|| {
            let mut req = build_post_request(
                uri.clone(),
                content_type.clone(),
                ReqBody::Once(black_box(mixed_body.clone())),
            );
            let file_size = rt.block_on(async {
                let form = req.form_data().await.expect("parse mixed multipart form");
                assert_eq!(form.fields.len(), 8);
                form.files
                    .get("attachment")
                    .expect("uploaded file part")
                    .size()
            });
            assert_eq!(file_size, 4096);
            // Drop `req` inside a runtime context so temporary file cleanup can spawn cleanly.
            let _guard = rt.enter();
            drop(req);
        });
    });
    group.finish();
}

fn benches(c: &mut Criterion) {
    bench_parse_queries(c);
    bench_parse_form_urlencoded(c);
    bench_parse_json(c);
    bench_extractible_multi_source(c);
    #[cfg(feature = "multipart")]
    bench_multipart_form_data(c);
}

criterion_group!(extractors_and_multipart, benches);
criterion_main!(extractors_and_multipart);
