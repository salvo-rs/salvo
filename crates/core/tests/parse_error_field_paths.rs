//! Integration tests for field-path reporting in request deserialization errors.

use salvo_core::catcher::Catcher;
use salvo_core::extract::{FormBody, JsonBody, QueryParam};
use salvo_core::http::ResBody;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use serde::Deserialize;

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct NestedProfile {
    age: u32,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct CreateAccount {
    username: String,
    profile: NestedProfile,
}

#[derive(Debug, Deserialize, Extractible)]
#[salvo(extract(default_source(from = "body")))]
struct MixedExtractInput {
    #[salvo(extract(source(from = "query")))]
    #[allow(dead_code)]
    page: u32,
    #[allow(dead_code)]
    profile: NestedProfile,
}

#[handler]
async fn inspect_error_detail(res: &mut Response, ctrl: &mut FlowCtrl) {
    if let ResBody::Error(err) = &res.body
        && err.code == StatusCode::BAD_REQUEST
    {
        let detail = err.detail.clone().unwrap_or_default();
        res.render(detail);
        ctrl.skip_rest();
    }
}

#[handler]
async fn create_account_json(_body: JsonBody<CreateAccount>) -> &'static str {
    "ok"
}

#[handler]
async fn create_account_form(_body: FormBody<NestedProfile>) -> &'static str {
    "ok"
}

#[handler]
async fn mixed_extract(_input: MixedExtractInput) -> &'static str {
    "ok"
}

#[handler]
async fn query_extract(_q: QueryParam<u32>) -> &'static str {
    "ok"
}

#[tokio::test]
async fn catcher_receives_field_path_in_status_error_detail_for_json_form_and_extractible() {
    let router = Router::new()
        .push(Router::with_path("json").post(create_account_json))
        .push(Router::with_path("form").post(create_account_form))
        .push(Router::with_path("mixed").post(mixed_extract))
        .push(Router::with_path("query").get(query_extract));
    let service = Service::new(router).catcher(Catcher::default().hoop(inspect_error_detail));

    // Nested JSON field type mismatch reports `profile.age`.
    let mut res = TestClient::post("http://localhost/json")
        .add_header("content-type", "application/json", true)
        .body(r#"{"username":"alice","profile":{"age":"not_u32"}}"#)
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
    let detail = res.take_string().await.expect("error detail");
    assert!(
        detail.contains("field `profile.age`"),
        "expected nested field path in detail, got: {detail}"
    );

    // Form body field type mismatch reports `age`.
    let mut res = TestClient::post("http://localhost/form")
        .raw_form("age=abc")
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
    let detail = res.take_string().await.expect("error detail");
    assert!(
        detail.contains("field `age`"),
        "expected form field path in detail, got: {detail}"
    );

    // Multi-source `#[derive(Extractible)]` query field mismatch reports `page`.
    let mut res = TestClient::post("http://localhost/mixed?page=bad")
        .add_header("content-type", "application/json", true)
        .body(r#"{"profile":{"age":18}}"#)
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
    let detail = res.take_string().await.expect("error detail");
    assert!(
        detail.contains("field `page`"),
        "expected extractible query field path in detail, got: {detail}"
    );

    // Multi-source `#[derive(Extractible)]` nested JSON field mismatch reports `profile.age`.
    let mut res = TestClient::post("http://localhost/mixed?page=1")
        .add_header("content-type", "application/json", true)
        .body(r#"{"profile":{"age":"bad"}}"#)
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
    let detail = res.take_string().await.expect("error detail");
    assert!(
        detail.contains("field `profile.age`"),
        "expected extractible nested JSON field path in detail, got: {detail}"
    );
}
