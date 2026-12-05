//! Endpoints wrapped with `.hoop()`, `.hoop_when()`, `.hooped()`, or `.arc()`
//! retain their OpenAPI operation metadata and runtime middleware behavior.

use salvo_core::prelude::*;
use salvo_oapi::{OpenApi, endpoint};
use serde_json::json;

#[handler]
async fn noop_hoop() {}

#[endpoint(operation_id = "list_items")]
async fn list_items() -> &'static str {
    "items"
}

#[endpoint(operation_id = "create_item")]
async fn create_item() -> &'static str {
    "created"
}

#[endpoint(operation_id = "archive_item")]
async fn archive_item() -> &'static str {
    "archived"
}

struct TypeDataEndpoint;

fn custom_endpoint() -> salvo_oapi::Endpoint {
    salvo_oapi::Endpoint {
        operation: salvo_oapi::Operation::new().operation_id("custom_type_data_op"),
        ..salvo_oapi::Endpoint::new(salvo_oapi::Operation::new(), salvo_oapi::Components::new())
    }
}

#[async_trait]
impl Handler for TypeDataEndpoint {
    fn type_data(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        static CREATOR: fn() -> salvo_oapi::Endpoint = custom_endpoint;
        Some(&CREATOR)
    }

    async fn handle(
        &self,
        _req: &mut Request,
        _depot: &mut Depot,
        res: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        res.render("type-data");
    }
}

#[test]
fn wrapped_handlers_preserve_openapi_operations_and_type_data() {
    let router = Router::new()
        .push(
            Router::with_path("items")
                .get(list_items.hoop(noop_hoop))
                .post(create_item.hoop_when(noop_hoop, |_, _| true)),
        )
        .push(Router::with_path("items/archive").post(archive_item.arc()))
        .push(
            Router::with_path("items/custom").get(TypeDataEndpoint.hooped().hoop(noop_hoop).arc()),
        );

    let doc = json!(OpenApi::new("test", "1.0").merge_router(&router));
    assert_eq!(doc["paths"]["/items"]["get"]["operationId"], "list_items");
    assert_eq!(doc["paths"]["/items"]["post"]["operationId"], "create_item");
    assert_eq!(
        doc["paths"]["/items/archive"]["post"]["operationId"],
        "archive_item"
    );
    assert_eq!(
        doc["paths"]["/items/custom"]["get"]["operationId"],
        "custom_type_data_op"
    );
}
