//! Flattened extractors must initialize the body required by their descendants.

#![cfg(feature = "test")]

use salvo_core::http::StatusCode;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_core::{Router, Service, Writer, handler};
use serde::Deserialize;

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
#[salvo(extract(default_source(from = "body")))]
struct BodyData {
    #[serde(default)]
    value: String,
}

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
struct Middle {
    #[salvo(extract(flatten))]
    body: BodyData,
}

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
#[salvo(extract(default_source(from = "query")))]
struct Outer {
    token: String,
    #[salvo(extract(flatten))]
    middle: Middle,
}

#[handler]
async fn nested(data: Outer) -> String {
    format!("{}:{}", data.token, data.middle.body.value)
}

#[tokio::test]
async fn nested_flatten_initializes_descendant_body_default_source() {
    let service = Service::new(Router::new().post(nested));
    for (content_type, body) in [
        ("application/json", r#"{"value":"accepted"}"#),
        ("application/x-www-form-urlencoded", "value=accepted"),
        (
            "multipart/form-data; boundary=test",
            "--test\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\naccepted\r\n--test--\r\n",
        ),
    ] {
        let mut response = TestClient::post("http://localhost/?token=query")
            .add_header("content-type", content_type, true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "query:accepted");
    }
}

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
struct FieldBodyData {
    #[salvo(extract(source(from = "body")))]
    value: String,
}

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
struct FieldOuter {
    #[salvo(extract(flatten))]
    body: FieldBodyData,
}

#[handler]
async fn nested_field(data: FieldOuter) -> String {
    data.body.value
}

#[tokio::test]
async fn flatten_initializes_descendant_body_field_source() {
    let service = Service::new(Router::new().post(nested_field));
    for (content_type, body) in [
        ("application/json", r#"{"value":"accepted"}"#),
        ("application/x-www-form-urlencoded", "value=accepted"),
    ] {
        let mut response = TestClient::post("http://localhost/")
            .add_header("content-type", content_type, true)
            .body(body)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(response.take_string().await.unwrap(), "accepted");
    }
}

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
struct SubFlags {
    #[salvo(extract(source(from = "header"), rename = "x-actor"))]
    actor: String,
    #[serde(default)]
    is_admin: bool,
}

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
#[salvo(extract(default_source(from = "body", parse = "json")))]
struct DefaultFlattenBody {
    username: String,
    #[salvo(extract(flatten))]
    flags: SubFlags,
}

#[derive(Debug, Deserialize, salvo_core::macros::Extractible)]
#[salvo(extract(default_source(from = "body", parse = "json")))]
struct OptInInheritFlattenBody {
    username: String,
    #[salvo(extract(flatten(inherit)))]
    flags: SubFlags,
}

#[handler]
async fn handle_default_flatten(payload: DefaultFlattenBody) -> String {
    format!(
        "{}:{}:{}",
        payload.username, payload.flags.actor, payload.flags.is_admin
    )
}

#[handler]
async fn handle_opt_in_inherit(payload: OptInInheritFlattenBody) -> String {
    format!(
        "{}:{}:{}",
        payload.username, payload.flags.actor, payload.flags.is_admin
    )
}

#[tokio::test]
async fn plain_flatten_isolates_unannotated_fields_by_default_unless_inherit_opted_in() {
    let service = Service::new(
        Router::new()
            .push(Router::with_path("default").post(handle_default_flatten))
            .push(Router::with_path("inherit").post(handle_opt_in_inherit)),
    );

    let mut isolated = TestClient::post("http://localhost/default")
        .add_header("content-type", "application/json", true)
        .add_header("x-actor", "alice", true)
        .body(r#"{"username":"alice","is_admin":true}"#)
        .send(&service)
        .await;
    assert_eq!(isolated.status_code, Some(StatusCode::OK));
    assert_eq!(isolated.take_string().await.unwrap(), "alice:alice:false");

    let mut inherited = TestClient::post("http://localhost/inherit")
        .add_header("content-type", "application/json", true)
        .add_header("x-actor", "alice", true)
        .body(r#"{"username":"alice","is_admin":true}"#)
        .send(&service)
        .await;
    assert_eq!(inherited.status_code, Some(StatusCode::OK));
    assert_eq!(inherited.take_string().await.unwrap(), "alice:alice:true");
}
