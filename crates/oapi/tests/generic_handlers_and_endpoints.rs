//! Generic `#[handler]` and `#[endpoint]` functions/impls and per-document `NameRegistry`
//! isolation.

use salvo_core::http::StatusError;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_oapi::extract::JsonBody;
use salvo_oapi::naming::FlexNamer;
use salvo_oapi::{ComposeSchema, OpenApi, ToSchema, endpoint};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
struct ItemDto {
    id: u32,
    label: String,
}

#[handler]
async fn repeat_handler<const N: usize>() -> String {
    let _: Self = Self::new();
    "x".repeat(N)
}

#[endpoint]
async fn echo_endpoint<T>(body: JsonBody<T>) -> Result<Json<T>, StatusError>
where
    T: for<'de> Deserialize<'de> + Serialize + ToSchema + ComposeSchema + Send + Sync + 'static,
{
    let _: Self = Self::new();
    Ok(Json(body.into_inner()))
}

struct PresetEndpoint<T> {
    value: T,
}

#[endpoint(status_codes(200, 400))]
impl<T> PresetEndpoint<T>
where
    T: Clone + Serialize + ToSchema + ComposeSchema + Send + Sync + 'static,
{
    async fn handle(&self) -> Result<Json<T>, StatusError> {
        Ok(Json(self.value.clone()))
    }
}

#[tokio::test]
async fn generic_handlers_endpoints_and_isolated_namers_work_end_to_end() {
    let router = Router::new()
        .push(Router::with_path("repeat").get(repeat_handler::<4>::new()))
        .push(Router::with_path("echo/item").post(echo_endpoint::<ItemDto>::new()))
        .push(Router::with_path("echo/text").post(echo_endpoint::<String>::default()))
        .push(Router::with_path("preset").get(PresetEndpoint {
            value: ItemDto {
                id: 7,
                label: "preset".to_owned(),
            },
        }));

    // Two OpenApi documents with distinct namers produce isolated component names.
    let short_doc = json!(
        OpenApi::new("short", "1.0")
            .namer(
                FlexNamer::new()
                    .short_mode(true)
                    .generic_delimiter('_', '_')
            )
            .merge_router(&router)
    );
    let full_doc = json!(OpenApi::new("full", "1.0").merge_router(&router));

    assert!(short_doc["components"]["schemas"]["ItemDto"].is_object());
    assert!(
        full_doc["components"]["schemas"]
            .as_object()
            .unwrap()
            .keys()
            .any(|k| k.ends_with(".ItemDto"))
    );

    // Unannotated `Result<Json<T>, StatusError>` converges error responses under `default`
    // instead of emitting 39 error status codes, while `status_codes(200, 400)` materializes `400`.
    let echo_responses = short_doc["paths"]["/echo/item"]["post"]["responses"]
        .as_object()
        .unwrap();
    assert_eq!(echo_responses.len(), 2);
    assert!(echo_responses.contains_key("200"));
    assert!(echo_responses.contains_key("default"));
    assert!(!echo_responses.contains_key("418"));

    let preset_responses = short_doc["paths"]["/preset"]["get"]["responses"]
        .as_object()
        .unwrap();
    assert_eq!(preset_responses.len(), 2);
    assert!(preset_responses.contains_key("200"));
    assert!(preset_responses.contains_key("400"));
    assert!(!preset_responses.contains_key("default"));

    // Distinct generic monomorphizations receive distinct operationIds.
    assert_ne!(
        short_doc["paths"]["/echo/item"]["post"]["operationId"],
        short_doc["paths"]["/echo/text"]["post"]["operationId"]
    );

    let service = Service::new(router);
    let mut rep_res = TestClient::get("http://127.0.0.1:5800/repeat")
        .send(&service)
        .await;
    assert_eq!(rep_res.take_string().await.unwrap(), "xxxx");

    let mut echo_res = TestClient::post("http://127.0.0.1:5800/echo/item")
        .json(&ItemDto {
            id: 42,
            label: "salvo".to_owned(),
        })
        .send(&service)
        .await;
    assert_eq!(
        echo_res.take_json::<ItemDto>().await.unwrap(),
        ItemDto {
            id: 42,
            label: "salvo".to_owned(),
        }
    );
}
