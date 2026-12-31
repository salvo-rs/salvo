//! Parity tests for `#[endpoint]` / `#[handler]` optional extractors, return types, and
//! destructuring.
#![allow(missing_docs, clippy::unwrap_used)]

#[cfg(feature = "fs")]
use std::convert::Infallible;

#[cfg(feature = "fs")]
use salvo_core::fs::NamedFile;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
#[cfg(feature = "multipart")]
use salvo_oapi::extract::FormFile;
use salvo_oapi::extract::{JsonBody, PathParam, QueryParam};
use salvo_oapi::schema::{AnyOf, BasicType, Discriminator, Object, Schema, SchemaType};
use salvo_oapi::{
    Components, EndpointOutRegister, OpenApi, Operation, RefOr, ToResponse, ToResponses, ToSchema,
    endpoint,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, ToSchema)]
struct ItemPayload {
    title: String,
}

#[derive(Debug, Serialize)]
struct ConstrainedAnyOfPayload {
    kind: String,
}

impl ToSchema for ConstrainedAnyOfPayload {
    fn to_schema(_components: &mut Components) -> RefOr<Schema> {
        let mut any_of = AnyOf::new()
            .item(Object::new().property("kind", Object::with_type(BasicType::String)))
            .discriminator(Discriminator::new("kind"));
        any_of.schema_type = SchemaType::basic(BasicType::Object);
        RefOr::Type(Schema::AnyOf(any_of))
    }
}

#[derive(Debug, Serialize, ToResponse)]
#[salvo(response(description = "Reusable component response"))]
struct CustomItemResponse {
    id: u64,
}

impl Scribe for CustomItemResponse {
    fn render(self, res: &mut Response) {
        res.render(Json(self));
    }
}

/// Custom default response contract.
#[derive(Debug, Deserialize, Serialize, ToResponses)]
#[salvo(response(status_code = "default", description = "Custom default response"))]
struct CustomDefaultItemResponse {
    id: u64,
}

impl Scribe for CustomDefaultItemResponse {
    fn render(self, res: &mut Response) {
        res.render(Json(self));
    }
}

struct ManualDefaultResponse(String);

impl Scribe for ManualDefaultResponse {
    fn render(self, res: &mut Response) {
        res.render(self.0);
    }
}

impl EndpointOutRegister for ManualDefaultResponse {
    fn register(components: &mut Components, operation: &mut Operation) {
        let schema = String::to_schema(components);
        operation.responses.insert(
            "default",
            salvo_oapi::Response::new("Manual default").add_content("text/plain", schema),
        );
    }
}

struct ProfileAResponse;

impl Scribe for ProfileAResponse {
    fn render(self, res: &mut Response) {
        res.render("a");
    }
}

impl EndpointOutRegister for ProfileAResponse {
    fn register(components: &mut Components, operation: &mut Operation) {
        let item_schema = ItemPayload::to_schema(components);
        let hdr_schema = String::to_schema(components);
        operation.merge_response(
            components,
            "200",
            salvo_oapi::Response::new("Profile A")
                .add_content(
                    "application/json;profile=a",
                    salvo_oapi::Content::new(item_schema),
                )
                .add_header(
                    "X-Meta",
                    salvo_oapi::Header::with_content(
                        "application/json",
                        salvo_oapi::Content::new(hdr_schema),
                    ),
                ),
        );
    }
}

struct ProfileBResponse;

impl Scribe for ProfileBResponse {
    fn render(self, res: &mut Response) {
        res.render("b");
    }
}

impl EndpointOutRegister for ProfileBResponse {
    fn register(components: &mut Components, operation: &mut Operation) {
        let str_schema = String::to_schema(components);
        let int_schema = u64::to_schema(components);
        operation.merge_response(
            components,
            "200",
            salvo_oapi::Response::new("Profile B")
                .add_content(
                    "application/json;profile=b",
                    salvo_oapi::Content::new(str_schema),
                )
                .add_header(
                    "X-Meta",
                    salvo_oapi::Header::with_content(
                        "application/json",
                        salvo_oapi::Content::new(int_schema),
                    ),
                ),
        );
    }
}

#[endpoint]
async fn create_item(
    PathParam(org_id): PathParam<u64>,
    page: Option<QueryParam<u32>>,
    JsonBody(ItemPayload { title }): JsonBody<ItemPayload>,
) -> (StatusCode, Json<String>) {
    let page = page.map(|p| p.into_inner()).unwrap_or(1);
    (
        StatusCode::CREATED,
        Json(format!("{org_id}:{page}:{title}")),
    )
}

#[endpoint(status_codes(201, 400))]
async fn create_item_explicit_status(
    JsonBody(payload): JsonBody<ItemPayload>,
) -> Result<(StatusCode, Json<ItemPayload>), StatusError> {
    Ok((StatusCode::CREATED, Json(payload)))
}

#[endpoint]
async fn dual_status_tuples(
    flag: Option<QueryParam<bool>>,
) -> Result<(StatusCode, Json<ItemPayload>), (StatusCode, Text<String>)> {
    if flag.map(|q| q.into_inner()).unwrap_or(false) {
        Ok((
            StatusCode::CREATED,
            Json(ItemPayload {
                title: "created".into(),
            }),
        ))
    } else {
        Err((StatusCode::BAD_REQUEST, Text::Plain("bad".into())))
    }
}

#[cfg(feature = "rfc9457")]
#[endpoint(status_codes(201, 400))]
async fn create_item_or_problem(
    JsonBody(payload): JsonBody<ItemPayload>,
) -> Result<(StatusCode, Json<ItemPayload>), salvo_core::http::PlainProblem> {
    Ok((StatusCode::CREATED, Json(payload)))
}

#[endpoint]
async fn maybe_item(payload: Option<JsonBody<ItemPayload>>) -> Option<Text<String>> {
    payload.map(|JsonBody(item)| Text::Plain(item.title))
}

#[cfg(feature = "multipart")]
#[endpoint]
async fn maybe_upload(upload: Option<FormFile>) -> &'static str {
    if upload.is_some() { "uploaded" } else { "none" }
}

#[endpoint]
async fn bounce() -> Redirect {
    Redirect::other("/next")
}

#[endpoint(status_codes(301, 399))]
async fn bounce_permanent() -> Redirect {
    Redirect::with_status_code(StatusCode::MOVED_PERMANENTLY, "/next").unwrap()
}

#[cfg(feature = "fs")]
#[endpoint]
async fn download() -> Result<NamedFile, Infallible> {
    unreachable!("schema registration check only")
}

#[cfg(feature = "fs")]
#[endpoint(status_codes(206))]
async fn download_range() -> NamedFile {
    unreachable!("schema registration check only")
}

#[cfg(feature = "fs")]
#[endpoint]
async fn fallible_download() -> salvo_core::Result<NamedFile> {
    NamedFile::open("nonexistent.bin").await
}

#[cfg(feature = "fs")]
#[endpoint]
async fn json_or_file() -> Result<Json<ItemPayload>, NamedFile> {
    unreachable!("schema registration check only")
}

#[cfg(feature = "fs")]
#[endpoint]
async fn file_or_json() -> Result<NamedFile, Json<ItemPayload>> {
    unreachable!("schema registration check only")
}

#[cfg(feature = "fs")]
#[endpoint]
async fn string_or_file() -> Result<String, NamedFile> {
    unreachable!("schema registration check only")
}

#[endpoint]
async fn anyof_then_string() -> Result<Json<ConstrainedAnyOfPayload>, Json<String>> {
    Err(Json("plain".into()))
}

#[endpoint]
async fn string_then_anyof() -> Result<Json<String>, Json<ConstrainedAnyOfPayload>> {
    Ok(Json("plain".into()))
}

#[endpoint(status_codes(200))]
async fn tuple_or_plain() -> Result<(StatusCode, Json<ItemPayload>), String> {
    Ok((StatusCode::OK, Json(ItemPayload { title: "ok".into() })))
}

#[endpoint]
async fn tuple_or_plain_unfiltered() -> Result<(StatusCode, Json<ItemPayload>), String> {
    Ok((StatusCode::OK, Json(ItemPayload { title: "ok".into() })))
}

#[cfg(feature = "fs")]
#[endpoint]
async fn tuple_or_file_unfiltered() -> Result<(StatusCode, Json<ItemPayload>), NamedFile> {
    unreachable!("schema registration check only")
}

#[endpoint]
async fn ref_tuple_or_plain() -> Result<(StatusCode, CustomItemResponse), String> {
    Ok((StatusCode::OK, CustomItemResponse { id: 1 }))
}

#[endpoint]
async fn plain_or_ref_response() -> Result<String, CustomItemResponse> {
    Ok("ok".into())
}

#[endpoint(
    responses((status_code = 200, description = "Custom plain", body = String)),
    status_codes(200)
)]
async fn explicit_override_tuple() -> (StatusCode, Json<ItemPayload>) {
    (
        StatusCode::OK,
        Json(ItemPayload {
            title: "ignored-in-doc".into(),
        }),
    )
}

#[endpoint]
async fn custom_default_in_tuple() -> (StatusCode, CustomDefaultItemResponse) {
    (StatusCode::ACCEPTED, CustomDefaultItemResponse { id: 42 })
}

#[endpoint(status_codes(201))]
async fn custom_default_in_tuple_explicit() -> (StatusCode, CustomDefaultItemResponse) {
    (StatusCode::CREATED, CustomDefaultItemResponse { id: 42 })
}

#[endpoint]
async fn custom_default_in_tuple_or_plain()
-> Result<(StatusCode, CustomDefaultItemResponse), String> {
    Ok((StatusCode::OK, CustomDefaultItemResponse { id: 42 }))
}

#[endpoint]
async fn manual_default_in_tuple() -> (StatusCode, ManualDefaultResponse) {
    (StatusCode::ACCEPTED, ManualDefaultResponse("ok".into()))
}

#[endpoint]
async fn parameterized_media_and_content_headers() -> Result<ProfileAResponse, ProfileBResponse> {
    Ok(ProfileAResponse)
}

#[handler]
async fn handler_destructure(
    PathParam(id): PathParam<u32>,
    JsonBody(ItemPayload { title }): JsonBody<ItemPayload>,
    _: QueryParam<u32, false>,
) -> String {
    format!("{id}:{title}")
}

#[tokio::test]
async fn endpoint_registers_optional_args_return_types_and_destructures_inputs() {
    let router = Router::new()
        .push(Router::with_path("/orgs/{org_id}/items").post(create_item))
        .push(Router::with_path("/items-explicit").post(create_item_explicit_status))
        .push(Router::with_path("/dual-tuples").get(dual_status_tuples))
        .push(Router::with_path("/maybe").post(maybe_item))
        .push(Router::with_path("/bounce").get(bounce))
        .push(Router::with_path("/bounce-permanent").get(bounce_permanent))
        .push(Router::with_path("/anyof-then-string").get(anyof_then_string))
        .push(Router::with_path("/string-then-anyof").get(string_then_anyof))
        .push(Router::with_path("/tuple-or-plain").get(tuple_or_plain))
        .push(Router::with_path("/tuple-or-plain-unfiltered").get(tuple_or_plain_unfiltered))
        .push(Router::with_path("/ref-tuple-or-plain").get(ref_tuple_or_plain))
        .push(Router::with_path("/plain-or-ref").get(plain_or_ref_response))
        .push(Router::with_path("/explicit-override-tuple").get(explicit_override_tuple))
        .push(Router::with_path("/custom-default-tuple").get(custom_default_in_tuple))
        .push(
            Router::with_path("/custom-default-tuple-explicit")
                .get(custom_default_in_tuple_explicit),
        )
        .push(
            Router::with_path("/custom-default-tuple-or-plain")
                .get(custom_default_in_tuple_or_plain),
        )
        .push(Router::with_path("/manual-default-tuple").get(manual_default_in_tuple))
        .push(Router::with_path("/profiles").get(parameterized_media_and_content_headers))
        .push(Router::with_path("/plain/{id}").post(handler_destructure));
    #[cfg(feature = "multipart")]
    let router = router.push(Router::with_path("/maybe-upload").post(maybe_upload));
    #[cfg(feature = "fs")]
    let router = router
        .push(Router::with_path("/download").get(download))
        .push(Router::with_path("/download-range").get(download_range))
        .push(Router::with_path("/maybe-download").get(fallible_download))
        .push(Router::with_path("/json-or-file").get(json_or_file))
        .push(Router::with_path("/file-or-json").get(file_or_json))
        .push(Router::with_path("/string-or-file").get(string_or_file))
        .push(Router::with_path("/tuple-or-file-unfiltered").get(tuple_or_file_unfiltered));
    #[cfg(feature = "rfc9457")]
    let router = router.push(Router::with_path("/items-problem").post(create_item_or_problem));

    let doc = OpenApi::new("parity", "1.0.0").merge_router(&router);
    let spec = serde_json::to_value(&doc).unwrap();

    // Destructured PathParam(org_id) preserves parameter name `org_id` and required=true;
    // Option<QueryParam<u32>> registers `page` with required=false.
    let create_op = &spec["paths"]["/orgs/{org_id}/items"]["post"];
    let params = create_op["parameters"].as_array().unwrap();
    assert!(
        params
            .iter()
            .any(|p| p["name"] == "org_id" && p["in"] == "path" && p["required"] == true)
    );
    assert!(
        params
            .iter()
            .any(|p| p["name"] == "page" && p["in"] == "query" && p["required"] == false)
    );
    assert_eq!(create_op["requestBody"]["required"], true);
    // Unannotated `(StatusCode, Json<String>)` documents the payload under `default`
    // rather than falsely claiming `200` or dumping 60+ status codes.
    assert!(create_op["responses"].get("200").is_none());
    assert!(create_op["responses"].get("418").is_none());
    assert_eq!(
        create_op["responses"]["default"]["content"]["application/json"]["schema"]["type"],
        "string"
    );

    // With `#[endpoint(status_codes(201, 400))]`, `(StatusCode, Json<ItemPayload>)`
    // materializes `201` with the `ItemPayload` schema while keeping `400` from `StatusError`.
    let explicit_op = &spec["paths"]["/items-explicit"]["post"];
    assert_eq!(
        explicit_op["responses"]["201"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/endpoint_handler_parity.ItemPayload"
    );
    assert!(explicit_op["responses"]["400"].is_object());
    assert!(explicit_op["responses"].get("default").is_none());
    assert!(explicit_op["responses"].get("200").is_none());

    // `Result<(StatusCode, Json<ItemPayload>), (StatusCode, Text<String>)>` merges
    // both branches into `default` and combines overlapping `application/json` schemas via `anyOf`.
    let dual_op = &spec["paths"]["/dual-tuples"]["get"];
    assert!(dual_op["responses"]["default"]["content"]["text/plain"].is_object());
    let json_any_of =
        dual_op["responses"]["default"]["content"]["application/json"]["schema"]["anyOf"]
            .as_array()
            .unwrap();
    assert_eq!(json_any_of.len(), 2);

    #[cfg(feature = "rfc9457")]
    {
        let prob_op = &spec["paths"]["/items-problem"]["post"];
        assert!(prob_op["responses"]["201"]["content"]["application/json"].is_object());
        assert!(
            prob_op["responses"]["201"]["content"]
                .get("application/problem+json")
                .is_none()
        );
        assert!(prob_op["responses"]["400"]["content"]["application/problem+json"].is_object());
        assert!(prob_op["responses"].get("default").is_none());
    }

    // Option<JsonBody<...>> / Option<FormFile> mark requestBody required=false;
    // Option<Text<String>> registers all Text media types on 200 plus 404.
    let maybe_op = &spec["paths"]["/maybe"]["post"];
    assert_eq!(maybe_op["requestBody"]["required"], false);
    assert_eq!(
        maybe_op["responses"]["200"]["content"]["text/plain"]["schema"]["type"],
        "string"
    );
    assert!(maybe_op["responses"]["200"]["content"]["text/html"].is_object());
    // `Text::Json` writes raw JSON (objects, arrays, scalars), so its schema must be unconstrained.
    assert!(
        maybe_op["responses"]["200"]["content"]["application/json"]["schema"]
            .get("type")
            .is_none()
    );
    assert!(maybe_op["responses"]["200"]["content"]["application/xml"].is_object());
    assert!(maybe_op["responses"]["404"].is_object());

    #[cfg(feature = "multipart")]
    {
        let upload_op = &spec["paths"]["/maybe-upload"]["post"];
        assert_eq!(upload_op["requestBody"]["required"], false);
        assert_eq!(
            upload_op["requestBody"]["content"]["multipart/form-data"]["schema"]["properties"]["upload"]
                ["format"],
            "binary"
        );
        assert!(
            upload_op["requestBody"]["content"]["multipart/form-data"]["schema"]
                .get("required")
                .is_none()
        );
    }

    // Redirect registers 3xx responses (including 301/303) with Location header and
    // preserves Location on custom 3xx codes filtered via `status_codes(...)`.
    let bounce_op = &spec["paths"]["/bounce"]["get"];
    assert!(bounce_op["responses"]["301"]["headers"]["Location"].is_object());
    assert!(bounce_op["responses"]["303"]["headers"]["Location"].is_object());
    let bounce_perm_op = &spec["paths"]["/bounce-permanent"]["get"];
    assert!(bounce_perm_op["responses"]["301"]["headers"]["Location"].is_object());
    assert!(bounce_perm_op["responses"]["399"]["headers"]["Location"].is_object());
    assert!(bounce_perm_op["responses"].get("303").is_none());
    #[cfg(feature = "fs")]
    {
        let download_op = &spec["paths"]["/download"]["get"];
        assert_eq!(
            download_op["responses"]["200"]["content"]["*/*"]["schema"]["format"],
            "binary"
        );
        assert_eq!(
            download_op["responses"]["206"]["content"]["*/*"]["schema"]["format"],
            "binary"
        );
        assert!(download_op["responses"]["206"]["headers"]["Content-Range"].is_object());
        assert!(download_op["responses"]["304"].is_object());
        assert!(download_op["responses"]["304"].get("content").is_none());
        assert!(download_op["responses"]["412"].is_object());
        assert!(download_op["responses"]["416"]["headers"]["Content-Range"].is_object());
        assert!(download_op["responses"].get("404").is_none());

        let range_op = &spec["paths"]["/download-range"]["get"];
        assert_eq!(
            range_op["responses"]["206"]["content"]["*/*"]["schema"]["format"],
            "binary"
        );
        assert!(range_op["responses"].get("200").is_none());
        assert!(range_op["responses"].get("default").is_none());

        let maybe_dl_op = &spec["paths"]["/maybe-download"]["get"];
        assert!(maybe_dl_op["responses"]["200"].is_object());
        assert!(maybe_dl_op["responses"]["206"].is_object());
        assert!(maybe_dl_op["responses"]["default"].is_object());
        assert!(maybe_dl_op["responses"].get("418").is_none());

        // `Result<Json<ItemPayload>, NamedFile>` and `Result<NamedFile, Json<ItemPayload>>`
        // preserve both `application/json` (combining `ItemPayload` and the wildcard file
        // alternative via `anyOf`) and `*/*` on `200` regardless of branch order.
        for path in ["/json-or-file", "/file-or-json"] {
            let mixed_op = &spec["paths"][path]["get"];
            let json_items = mixed_op["responses"]["200"]["content"]["application/json"]["schema"]
                ["anyOf"]
                .as_array()
                .unwrap();
            assert_eq!(json_items.len(), 2, "path={path}");
            assert!(
                json_items.iter().any(|item| {
                    item["$ref"] == "#/components/schemas/endpoint_handler_parity.ItemPayload"
                }),
                "path={path}"
            );
            assert!(
                json_items
                    .iter()
                    .any(|item| item["type"] == "string" && item["format"] == "binary"),
                "path={path}"
            );
            assert_eq!(
                mixed_op["responses"]["200"]["content"]["*/*"]["schema"]["format"], "binary",
                "path={path}"
            );
            assert_eq!(
                mixed_op["responses"]["206"]["content"]["*/*"]["schema"]["format"], "binary",
                "path={path}"
            );
        }

        // `Result<String, NamedFile>` also folds the wildcard binary representation into
        // `text/plain`.
        let string_file_items = spec["paths"]["/string-or-file"]["get"]["responses"]["200"]
            ["content"]["text/plain"]["schema"]["anyOf"]
            .as_array()
            .unwrap();
        assert_eq!(string_file_items.len(), 2);
        assert!(
            string_file_items
                .iter()
                .any(|item| item["type"] == "string" && item.get("format").is_none())
        );
        assert!(
            string_file_items
                .iter()
                .any(|item| item["type"] == "string" && item["format"] == "binary")
        );
    }

    // Constrained `AnyOf` schemas (with outer `type: object` and `discriminator`) keep their
    // constraints intact without imposing `type: object` onto merged sibling schemas.
    for path in ["/anyof-then-string", "/string-then-anyof"] {
        let schema = &spec["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]
            ["schema"];
        assert!(schema.get("type").is_none(), "path={path}");
        assert!(schema.get("discriminator").is_none(), "path={path}");
        let items = schema["anyOf"].as_array().unwrap();
        assert_eq!(items.len(), 2, "path={path}");
        assert!(
            items.iter().any(|item| {
                item["type"] == "object"
                    && item["discriminator"]["propertyName"] == "kind"
                    && item["anyOf"].is_array()
            }),
            "path={path}"
        );
        assert!(
            items
                .iter()
                .any(|item| item["type"] == "string" && item.get("anyOf").is_none()),
            "path={path}"
        );
    }

    // `Result<(StatusCode, Json<ItemPayload>), String>` with `status_codes(200)` merges
    // the tuple JSON schema into the inferred `200` `text/plain` response and drops `default`.
    let tuple_plain_op = &spec["paths"]["/tuple-or-plain"]["get"];
    assert_eq!(
        tuple_plain_op["responses"]["200"]["content"]["text/plain"]["schema"]["type"],
        "string"
    );
    assert_eq!(
        tuple_plain_op["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/endpoint_handler_parity.ItemPayload"
    );
    assert!(tuple_plain_op["responses"].get("default").is_none());

    // Without `status_codes`, `Result<(StatusCode, Json<ItemPayload>), String>` still merges
    // JSON into the overlapping `200` entry while keeping `default` for other status codes.
    let unfiltered_op = &spec["paths"]["/tuple-or-plain-unfiltered"]["get"];
    assert_eq!(
        unfiltered_op["responses"]["200"]["content"]["text/plain"]["schema"]["type"],
        "string"
    );
    assert_eq!(
        unfiltered_op["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/endpoint_handler_parity.ItemPayload"
    );
    assert_eq!(
        unfiltered_op["responses"]["default"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/endpoint_handler_parity.ItemPayload"
    );

    #[cfg(feature = "fs")]
    {
        // Bodyless statuses such as `304 Not Modified` stay bodyless when merging tuple templates.
        let tuple_file_op = &spec["paths"]["/tuple-or-file-unfiltered"]["get"];
        assert!(tuple_file_op["responses"]["200"]["content"]["application/json"].is_object());
        assert!(tuple_file_op["responses"]["200"]["content"]["*/*"].is_object());
        assert!(tuple_file_op["responses"]["304"].get("content").is_none());
    }

    // `ToResponse` component `$ref` responses resolve through `components.responses`
    // when merged with overlapping alternatives (`Result<(StatusCode, R), String>` or
    // `Result<String, R>`).
    for path in ["/ref-tuple-or-plain", "/plain-or-ref"] {
        let ref_op = &spec["paths"][path]["get"];
        assert_eq!(
            ref_op["responses"]["200"]["content"]["text/plain"]["schema"]["type"], "string",
            "path={path}"
        );
        assert!(
            ref_op["responses"]["200"]["content"]["application/json"]["schema"]["properties"]["id"]
                .is_object(),
            "path={path}"
        );
    }

    // Explicit `#[endpoint(responses((status_code = 200, ...)))]` overrides inferred tuple
    // payloads for that status code rather than merging them in.
    let override_op = &spec["paths"]["/explicit-override-tuple"]["get"];
    assert_eq!(
        override_op["responses"]["200"]["description"],
        "Custom plain"
    );
    assert_eq!(
        override_op["responses"]["200"]["content"]["text/plain"]["schema"]["type"],
        "string"
    );
    assert!(
        override_op["responses"]["200"]["content"]
            .get("application/json")
            .is_none()
    );
    assert!(override_op["responses"].get("default").is_none());

    // `(StatusCode, CustomDefaultItemResponse)` where `CustomDefaultItemResponse` derives
    // `ToResponses` with `status_code = "default"` preserves its payload contract in `default`,
    // materializes into explicit `status_codes(...)`, and merges into overlapping `200` entries.
    let custom_default_op = &spec["paths"]["/custom-default-tuple"]["get"];
    assert_eq!(
        custom_default_op["responses"]["default"]["description"],
        "Custom default response"
    );
    assert!(
        custom_default_op["responses"]["default"]["content"]["application/json"]["schema"]["properties"]
            ["id"]
            .is_object()
    );

    let custom_default_explicit_op = &spec["paths"]["/custom-default-tuple-explicit"]["get"];
    assert!(
        custom_default_explicit_op["responses"]["201"]["content"]["application/json"]["schema"]["properties"]
            ["id"]
            .is_object()
    );
    assert!(
        custom_default_explicit_op["responses"]
            .get("default")
            .is_none()
    );

    let custom_default_or_plain_op = &spec["paths"]["/custom-default-tuple-or-plain"]["get"];
    assert_eq!(
        custom_default_or_plain_op["responses"]["200"]["content"]["text/plain"]["schema"]["type"],
        "string"
    );
    assert!(
        custom_default_or_plain_op["responses"]["200"]["content"]["application/json"]["schema"]["properties"]
            ["id"]
            .is_object()
    );
    assert!(
        custom_default_or_plain_op["responses"]["default"]["content"]["application/json"]["schema"]
            ["properties"]["id"]
            .is_object()
    );

    let manual_default_op = &spec["paths"]["/manual-default-tuple"]["get"];
    assert_eq!(
        manual_default_op["responses"]["default"]["content"]["text/plain"]["schema"]["type"],
        "string"
    );

    // Distinct parameterized media types (`profile=a` vs `profile=b`) remain separate entries,
    // and content-based response headers (`Header::with_content`) merge both schemas via `anyOf`.
    let profiles_op = &spec["paths"]["/profiles"]["get"];
    assert_eq!(
        profiles_op["responses"]["200"]["content"]["application/json;profile=a"]["schema"]["$ref"],
        "#/components/schemas/endpoint_handler_parity.ItemPayload"
    );
    assert_eq!(
        profiles_op["responses"]["200"]["content"]["application/json;profile=b"]["schema"]["type"],
        "string"
    );
    let hdr_any_of = profiles_op["responses"]["200"]["headers"]["X-Meta"]["content"]
        ["application/json"]["schema"]["anyOf"]
        .as_array()
        .unwrap();
    assert_eq!(hdr_any_of.len(), 2);
    assert!(
        profiles_op["responses"]["200"]["headers"]["X-Meta"]
            .get("schema")
            .is_none()
    );

    // Verify runtime behavior of destructured #[endpoint] and #[handler].
    let service = Service::new(router);
    let mut res = TestClient::post("http://localhost/orgs/7/items")
        .json(&ItemPayload {
            title: "book".into(),
        })
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::CREATED));
    assert_eq!(res.take_json::<String>().await.unwrap(), "7:1:book");

    let mut res = TestClient::post("http://localhost/plain/9")
        .json(&ItemPayload {
            title: "pen".into(),
        })
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    assert_eq!(res.take_string().await.unwrap(), "9:pen");

    let mut res = TestClient::get("http://localhost/custom-default-tuple")
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::ACCEPTED));
    assert_eq!(
        res.take_json::<CustomDefaultItemResponse>()
            .await
            .unwrap()
            .id,
        42
    );
}
