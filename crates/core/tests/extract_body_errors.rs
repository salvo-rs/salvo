//! Derived extractors must preserve request body read and parsing failures.

#![cfg(feature = "test")]

use salvo_core::http::StatusCode;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_core::{Request, Router, Service, handler};
use serde::Deserialize;

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
#[salvo(extract(default_source(from = "body")))]
struct BodyData {
    #[serde(default)]
    value: String,
}

#[handler]
async fn body_data(data: BodyData) -> String {
    format!("executed:{}", data.value)
}

#[handler]
async fn limit(req: &mut Request) {
    req.set_secure_max_size(8);
}

#[handler]
async fn stream_limit(req: &mut Request) {
    req.limit_body(8);
}

#[tokio::test]
async fn oversized_body_does_not_execute_handler_with_defaults() {
    let service = Service::new(Router::new().hoop(limit).post(body_data));
    for (content_type, body) in [
        ("application/json", r#"{"value":"too large"}"#),
        ("application/x-www-form-urlencoded", "value=too+large"),
    ] {
        let response = TestClient::post("http://localhost/")
            .add_header("content-type", content_type, true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::PAYLOAD_TOO_LARGE));
    }
}

#[tokio::test]
async fn streaming_body_limit_still_returns_payload_too_large() {
    let response = TestClient::post("http://localhost/")
        .add_header("content-type", "application/json", true)
        .body(r#"{"value":"too large"}"#)
        .send(Router::new().hoop(stream_limit).post(body_data))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::PAYLOAD_TOO_LARGE));
}

#[tokio::test]
async fn malformed_multipart_does_not_execute_handler_with_defaults() {
    let response = TestClient::post("http://localhost/")
        .add_header("content-type", "multipart/form-data", true)
        .body("missing boundary")
        .send(Router::new().post(body_data))
        .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
}

#[tokio::test]
async fn failed_body_read_does_not_execute_handler_with_defaults() {
    let service = Service::new(Router::new().post(body_data));
    for content_type in ["application/json", "application/x-www-form-urlencoded"] {
        let error: salvo_core::BoxedError = std::io::Error::other("disconnected").into();
        let stream =
            futures_util::stream::iter([Err::<hyper::body::Frame<bytes::Bytes>, _>(error)]);
        let body = salvo_core::http::ReqBody::Boxed {
            inner: Box::pin(http_body_util::StreamBody::new(stream)),
            fuse_config: None,
        };
        let response = TestClient::post("http://localhost/")
            .add_header("content-type", content_type, true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    }
}

#[tokio::test]
async fn successfully_parsed_body_still_supports_defaults() {
    let service = Service::new(Router::new().post(body_data));
    for (content_type, body, expected) in [
        ("application/json", "{}", "executed:"),
        ("application/json", r#"{"value":"ok"}"#, "executed:ok"),
        ("application/x-www-form-urlencoded", "", "executed:"),
        (
            "application/x-www-form-urlencoded",
            "value=ok",
            "executed:ok",
        ),
    ] {
        let mut response = TestClient::post("http://localhost/")
            .add_header("content-type", content_type, true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), expected);
    }
}

#[handler]
async fn tolerant_reader(req: &mut Request) {
    if req
        .content_type()
        .is_some_and(|mime| mime.subtype() == "json")
    {
        let _ = req.payload().await;
    } else {
        let _ = req.form_data().await;
    }
}

#[handler]
async fn access_consumed_body(req: &mut Request) {
    let _ = req.take_body();
    let _ = req.body_mut();
}

#[tokio::test]
async fn earlier_size_limit_failure_keeps_413_after_body_access() {
    let service = Service::new(
        Router::new()
            .hoop(limit)
            .hoop(tolerant_reader)
            .hoop(access_consumed_body)
            .post(body_data),
    );
    for (content_type, body) in [
        ("application/json", r#"{"value":"too large"}"#),
        ("application/x-www-form-urlencoded", "value=too+large"),
        (
            "multipart/form-data; boundary=b",
            "--b\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\ntoo large\r\n--b--\r\n",
        ),
    ] {
        let response = TestClient::post("http://localhost/")
            .add_header("content-type", content_type, true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::PAYLOAD_TOO_LARGE));
    }
}

#[tokio::test]
async fn earlier_transport_failure_still_prevents_handler_execution() {
    let service = Service::new(Router::new().hoop(tolerant_reader).post(body_data));
    for content_type in ["application/json", "application/x-www-form-urlencoded"] {
        let error: salvo_core::BoxedError = std::io::Error::other("disconnected").into();
        let stream =
            futures_util::stream::iter([Err::<hyper::body::Frame<bytes::Bytes>, _>(error)]);
        let body = salvo_core::http::ReqBody::Boxed {
            inner: Box::pin(http_body_util::StreamBody::new(stream)),
            fuse_config: None,
        };
        let response = TestClient::post("http://localhost/")
            .add_header("content-type", content_type, true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    }
}

#[tokio::test]
async fn form_or_query_only_falls_back_when_the_form_field_is_absent() {
    for url in ["http://localhost/", "http://localhost/?name=query"] {
        let mut req = TestClient::post(url)
            .add_header("content-type", "application/x-www-form-urlencoded", true)
            .body("name=form")
            .build();
        req.set_secure_max_size(4);
        assert!(matches!(
            req.try_form_or_query::<String>("name").await,
            Err(salvo_core::http::ParseError::PayloadTooLarge)
        ));
    }

    for (content_type, body, expected) in [
        ("text/plain", "text", "query"),
        ("application/x-www-form-urlencoded", "other=value", "query"),
        ("application/x-www-form-urlencoded", "name=form", "form"),
    ] {
        let mut req = TestClient::post("http://localhost/?name=query")
            .add_header("content-type", content_type, true)
            .body(body)
            .build();
        assert_eq!(
            req.try_form_or_query::<String>("name").await.unwrap(),
            expected
        );
    }
}

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
#[salvo(extract(default_source(from = "body")))]
struct TwoBodyInts {
    a: i32,
    b: i32,
}

#[handler]
async fn two_ints(data: TwoBodyInts) -> String {
    format!("{}:{}", data.a, data.b)
}

#[handler]
async fn optional_json_body(data: Option<salvo_core::extract::JsonBody<BodyData>>) -> String {
    format!("optional:{}", data.is_some())
}

#[tokio::test]
async fn scalar_or_malformed_json_cannot_populate_multi_field_or_defaulted_structs() {
    let two_service = Service::new(Router::new().post(two_ints));
    for payload in ["123", "[1,2]", "{broken"] {
        let response = TestClient::post("http://localhost/")
            .add_header("content-type", "application/json", true)
            .body(payload)
            .send(&two_service)
            .await;
        assert_eq!(
            response.status_code,
            Some(StatusCode::BAD_REQUEST),
            "{payload}"
        );
    }

    let defaulted_service = Service::new(Router::new().post(body_data));
    let response = TestClient::post("http://localhost/")
        .add_header("content-type", "application/json", true)
        .body("{broken")
        .send(&defaulted_service)
        .await;
    assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));

    let mut plus_json = TestClient::post("http://localhost/")
        .add_header("content-type", "application/problem+json", true)
        .body(r#"{"value":"rfc6838"}"#)
        .send(&defaulted_service)
        .await;
    assert_eq!(plus_json.status_code, Some(StatusCode::OK));
    assert_eq!(plus_json.take_string().await.unwrap(), "executed:rfc6838");
}

#[tokio::test]
async fn optional_body_extractor_preserves_payload_too_large_and_transport_errors() {
    let service = Service::new(Router::new().hoop(limit).post(optional_json_body));

    let oversized = TestClient::post("http://localhost/")
        .add_header("content-type", "application/json", true)
        .body(r#"{"value":"too large"}"#)
        .send(&service)
        .await;
    assert_eq!(oversized.status_code, Some(StatusCode::PAYLOAD_TOO_LARGE));

    let mut missing = TestClient::post("http://localhost/").send(&service).await;
    assert_eq!(missing.status_code, Some(StatusCode::OK));
    assert_eq!(missing.take_string().await.unwrap(), "optional:false");
}
