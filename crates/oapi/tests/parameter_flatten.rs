//! Flattened `ToParameters` structs merge OpenAPI parameters and extract at runtime.
use salvo_core::http::StatusCode;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_core::{Router, Service};
use salvo_oapi::{OpenApi, ToParameters, endpoint};
use serde_json::json;

#[derive(Debug, serde::Deserialize, ToParameters)]
struct Pagination {
    page: u32,
    #[serde(default = "default_per_page")]
    per_page: u32,
}

const fn default_per_page() -> u32 {
    20
}

#[derive(Debug, serde::Deserialize, ToParameters)]
#[salvo(parameters(default_parameter_in = Header))]
struct TraceHeader {
    #[salvo(parameter(rename = "x-trace-id"))]
    trace_id: String,
}

#[derive(Debug, serde::Deserialize, ToParameters)]
#[serde(deny_unknown_fields)]
struct ListItemsParams {
    #[salvo(parameter(parameter_in = Path))]
    tenant: String,
    #[salvo(parameter(flatten))]
    pagination: Pagination,
    #[salvo(parameter(flatten))]
    trace: TraceHeader,
}

#[endpoint]
async fn list_items(params: ListItemsParams) -> String {
    format!(
        "{}:{}:{}:{}",
        params.tenant, params.pagination.page, params.pagination.per_page, params.trace.trace_id
    )
}

#[tokio::test]
async fn flattened_to_parameters_registers_openapi_and_extracts_across_sources() {
    let router = Router::with_path("tenants/{tenant}/items").get(list_items);
    let doc = serde_json::to_value(OpenApi::new("test", "0.1.0").merge_router(&router)).unwrap();
    let parameters = doc["paths"]["/tenants/{tenant}/items"]["get"]["parameters"]
        .as_array()
        .expect("operation parameters array");

    let summary: Vec<_> = parameters
        .iter()
        .map(|p| json!({ "name": p["name"], "in": p["in"], "required": p["required"] }))
        .collect();
    assert_eq!(
        summary,
        vec![
            json!({ "name": "tenant", "in": "path", "required": true }),
            json!({ "name": "page", "in": "query", "required": true }),
            json!({ "name": "per_page", "in": "query", "required": false }),
            json!({ "name": "x-trace-id", "in": "header", "required": true }),
        ]
    );

    let service = Service::new(router);
    let mut ok = TestClient::get("http://localhost/tenants/acme/items?page=3")
        .add_header("x-trace-id", "tr-99", true)
        .send(&service)
        .await;
    assert_eq!(ok.status_code, Some(StatusCode::OK));
    assert_eq!(ok.take_string().await.unwrap(), "acme:3:20:tr-99");

    // `#[serde(deny_unknown_fields)]` on `ToParameters` rejects unexpected query parameters.
    let bad = TestClient::get("http://localhost/tenants/acme/items?page=3&unexpected=1")
        .add_header("x-trace-id", "tr-99", true)
        .send(&service)
        .await;
    assert_eq!(bad.status_code, Some(StatusCode::BAD_REQUEST));
}
