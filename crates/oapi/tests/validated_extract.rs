//! Integration tests for `Validated<E>` with OpenAPI `#[endpoint]` and `#[salvo(schema(...))]`.

use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_oapi::extract::{JsonBody, Validated};
use salvo_oapi::{OpenApi, ToSchema, endpoint};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, ToSchema, Validate)]
struct EditMessageGroupInput {
    #[salvo(schema(min_length = 2, max_length = 50, pattern = "^[a-z0-9 ]*$"))]
    new_name: Option<String>,
    #[salvo(schema(min_length = 1))]
    group_id: String,
}

#[endpoint(tags("Messages"))]
async fn edit_message_group(input: Validated<JsonBody<EditMessageGroupInput>>) -> String {
    format!(
        "{}:{}",
        input.group_id,
        input.new_name.as_deref().unwrap_or("unchanged")
    )
}

#[tokio::test]
async fn single_salvo_schema_attribute_drives_both_openapi_and_runtime_validation() {
    let router = Router::with_path("groups").post(edit_message_group);
    let doc = OpenApi::new("messages api", "1.0.0").merge_router(&router);
    let spec = serde_json::to_value(&doc).expect("OpenAPI JSON");

    // Verify OpenAPI schema metadata is registered through `Validated<JsonBody<T>>`.
    let body_ref = spec["paths"]["/groups"]["post"]["requestBody"]["content"]["application/json"]["schema"]["$ref"]
        .as_str()
        .expect("request body schema ref");
    let schema_ptr = &body_ref[1..];
    let schema = spec
        .pointer(schema_ptr)
        .expect("EditMessageGroupInput schema");
    assert_eq!(schema["properties"]["new_name"]["minLength"], 2);
    assert_eq!(schema["properties"]["new_name"]["maxLength"], 50);
    assert_eq!(schema["properties"]["new_name"]["pattern"], "^[a-z0-9 ]*$");

    let service = Service::new(router);

    // Runtime validation rejects invalid `new_name` without duplicate attributes.
    let bad = TestClient::post("http://localhost/groups")
        .add_header("content-type", "application/json", true)
        .body(r#"{"new_name":"X","group_id":"g1"}"#)
        .send(&service)
        .await;
    assert_eq!(bad.status_code, Some(StatusCode::BAD_REQUEST));

    // Runtime validation accepts conforming payload.
    let mut ok = TestClient::post("http://localhost/groups")
        .add_header("content-type", "application/json", true)
        .body(r#"{"new_name":"team alpha","group_id":"g1"}"#)
        .send(&service)
        .await;
    assert_eq!(ok.status_code, Some(StatusCode::OK));
    assert_eq!(ok.take_string().await.expect("text"), "g1:team alpha");
}
