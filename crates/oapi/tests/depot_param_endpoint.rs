//! Integration tests for `DepotParam` extraction in OpenAPI endpoints.

use std::sync::Arc;

use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_oapi::extract::{DepotParam, PathParam};
use salvo_oapi::{OpenApi, endpoint};

#[derive(Clone)]
struct NonSchemaAppState {
    prefix: Arc<str>,
}

#[handler]
async fn inject_app_state(depot: &mut Depot) {
    depot.insert_typed(NonSchemaAppState {
        prefix: Arc::from("item"),
    });
    depot.insert("tenant", String::from("acme"));
}

#[endpoint]
async fn get_item(
    id: PathParam<u32>,
    DepotParam(state): DepotParam<NonSchemaAppState>,
    tenant: DepotParam<String>,
    optional_flag: Option<DepotParam<bool>>,
) -> String {
    format!(
        "{}:{}:{}:{:?}",
        tenant.as_str(),
        state.prefix,
        *id,
        optional_flag.map(DepotParam::into_inner)
    )
}

#[tokio::test]
async fn endpoint_extracts_depot_params_without_polluting_openapi_spec() {
    let router = Router::new()
        .hoop(inject_app_state)
        .push(Router::with_path("items/{id}").get(get_item));

    let doc = OpenApi::new("depot param test", "1.0.0").merge_router(&router);
    let spec = serde_json::to_value(&doc).expect("serialize OpenAPI");

    let params = spec["paths"]["/items/{id}"]["get"]["parameters"]
        .as_array()
        .expect("parameters array");
    // Only `id` (PathParam) should appear in OpenAPI parameters; `DepotParam` args are omitted.
    assert_eq!(params.len(), 1);
    assert_eq!(params[0]["name"], "id");

    let mut res = TestClient::get("http://127.0.0.1:8698/items/42")
        .send(router)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    assert_eq!(
        res.take_string().await.expect("response text"),
        "acme:item:42:None"
    );
}
