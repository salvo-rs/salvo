//! Integration tests for `Validate` and `Validated<E>` request extractors.

use salvo_core::catcher::Catcher;
use salvo_core::extract::{FormBody, JsonBody, Validate, Validated};
use salvo_core::http::ResBody;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use serde::Deserialize;

#[allow(clippy::ptr_arg)]
fn disallow_reserved(name: &String) -> Result<(), &'static str> {
    if name.eq_ignore_ascii_case("root") {
        Err("reserved group name")
    } else {
        Ok(())
    }
}

#[derive(Debug, Deserialize, Validate)]
struct TagItem {
    #[salvo(schema(min_length = 2, max_length = 12))]
    label: String,
}

#[derive(Debug, Deserialize, Validate)]
struct GroupInput {
    #[salvo(schema(min_length = 2, max_length = 20, pattern = "^[a-z0-9 ]+$"))]
    #[salvo(validate(custom = disallow_reserved))]
    new_name: Option<String>,
    #[salvo(schema(minimum = 1, maximum = 100, multiple_of = 5))]
    quota: u32,
    #[salvo(schema(min_items = 1, max_items = 3))]
    #[salvo(validate(nested))]
    tags: Vec<TagItem>,
}

#[derive(Debug, Deserialize, Extractible, Validate)]
#[salvo(extract(default_source(from = "query")))]
struct PageFilter {
    #[salvo(validate(minimum = 1, maximum = 50))]
    limit: u32,
}

#[derive(Debug, Deserialize)]
struct CustomRuleQuery {
    code: String,
}

impl Validate for CustomRuleQuery {
    type Error = &'static str;

    fn validate(&self) -> Result<(), Self::Error> {
        if self.code.starts_with("OK-") {
            Ok(())
        } else {
            Err("code must start with `OK-`")
        }
    }
}

#[handler]
async fn expose_validation_detail(res: &mut Response, ctrl: &mut FlowCtrl) {
    if let ResBody::Error(err) = &res.body
        && err.code == StatusCode::BAD_REQUEST
    {
        res.render(format!(
            "{}: {}",
            err.brief,
            err.detail.as_deref().unwrap_or_default()
        ));
        ctrl.skip_rest();
    }
}

#[handler]
async fn update_group(input: Validated<JsonBody<GroupInput>>) -> String {
    format!(
        "{}:{}:{}",
        input.new_name.as_deref().unwrap_or("-"),
        input.quota,
        input.tags[0].label
    )
}

#[handler]
async fn list_items(filter: Validated<PageFilter>) -> String {
    format!("limit={}", filter.limit)
}

#[handler]
async fn check_code(code: Validated<FormBody<CustomRuleQuery>>) -> String {
    code.code.clone()
}

#[tokio::test]
async fn derive_validate_enforces_schema_and_validate_rules() {
    let router = Router::new()
        .push(Router::with_path("groups").post(update_group))
        .push(Router::with_path("items").get(list_items))
        .push(Router::with_path("codes").post(check_code));
    let service = Service::new(router).catcher(Catcher::default().hoop(expose_validation_detail));

    // Valid payload passes.
    let mut ok = TestClient::post("http://localhost/groups")
        .add_header("content-type", "application/json", true)
        .body(r#"{"new_name":"dev team","quota":25,"tags":[{"label":"rust"}]}"#)
        .send(&service)
        .await;
    assert_eq!(ok.status_code, Some(StatusCode::OK));
    assert_eq!(ok.take_string().await.expect("text"), "dev team:25:rust");

    // Multiple violations (pattern, range/multiple_of, nested Vec item length) are all reported.
    let mut bad = TestClient::post("http://localhost/groups")
        .add_header("content-type", "application/json", true)
        .body(r#"{"new_name":"A!","quota":103,"tags":[{"label":"x"}]}"#)
        .send(&service)
        .await;
    assert_eq!(bad.status_code, Some(StatusCode::BAD_REQUEST));
    let text = bad.take_string().await.expect("error text");
    assert!(text.contains("request validation failed"), "{text}");
    assert!(text.contains("field `new_name`"), "{text}");
    assert!(text.contains("field `quota`"), "{text}");
    assert!(text.contains("field `tags[0].label`"), "{text}");

    // Custom validator is enforced.
    let mut reserved = TestClient::post("http://localhost/groups")
        .add_header("content-type", "application/json", true)
        .body(r#"{"new_name":"root","quota":10,"tags":[{"label":"ops"}]}"#)
        .send(&service)
        .await;
    assert_eq!(reserved.status_code, Some(StatusCode::BAD_REQUEST));
    let text = reserved.take_string().await.expect("error text");
    assert!(text.contains("reserved group name"), "{text}");

    // Direct `#[derive(Extractible, Validate)]` struct works with `Validated<PageFilter>`.
    let mut bad_filter = TestClient::get("http://localhost/items?limit=99")
        .send(&service)
        .await;
    assert_eq!(bad_filter.status_code, Some(StatusCode::BAD_REQUEST));
    let text = bad_filter.take_string().await.expect("error text");
    assert!(text.contains("field `limit`"), "{text}");

    // Custom `impl Validate` works with `Validated<FormBody<T>>`.
    let mut bad_code = TestClient::post("http://localhost/codes")
        .raw_form("code=BAD-123")
        .send(&service)
        .await;
    assert_eq!(bad_code.status_code, Some(StatusCode::BAD_REQUEST));
    let text = bad_code.take_string().await.expect("error text");
    assert!(text.contains("code must start with `OK-`"), "{text}");
}
