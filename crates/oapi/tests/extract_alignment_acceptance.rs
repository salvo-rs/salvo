#![allow(clippy::unwrap_used, dead_code)]
//! End-to-end acceptance matrix verifying that `salvo-oapi` documentation matches
//! `salvo_core::extract` runtime behavior across mixed sources, ordered multi-source fallbacks,
//! renames, aliases, `deny_unknown_fields`, defaults, `Option<T>` extractors, and wildcard /
//! colliding path templates.

use salvo_core::http::StatusCode;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_oapi::extract::PathParam;
use salvo_oapi::{
    EndpointArgRegister, OpenApi, RouterExt, RouterIssue, ToParameters, ToSchema, endpoint,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
struct NonSchemaTraceId(String);

#[handler]
async fn inject_depot_trace(depot: &mut Depot) {
    depot.insert("traceId", "trace-xyz-99".to_owned());
    depot.insert("internalState", NonSchemaTraceId("internal".to_owned()));
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, ToSchema)]
struct ProjectMeta {
    tier: u32,
}

/// Case 1: Different fields extracted from different locations (`param`, `query`, `depot`, `body`).
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
#[salvo(extract(
    default_source(from = "body", parse = "json"),
    rename_all = "camelCase"
))]
struct CreateProjectInput {
    #[salvo(extract(source(from = "param"), rename = "org_id"))]
    org_id: u64,
    #[salvo(extract(source(from = "query")))]
    page: u32,
    #[salvo(extract(source(from = "query")))]
    dry_run: Option<bool>,
    #[salvo(extract(source(from = "depot")))]
    trace_id: String,
    /// Project display title.
    title: String,
    #[serde(default)]
    tags: Vec<String>,
    meta: ProjectMeta,
}

#[endpoint]
async fn create_project(input: CreateProjectInput) -> Json<Value> {
    Json(serde_json::to_value(input).unwrap())
}

#[tokio::test]
async fn mixed_param_query_depot_and_json_body_align_between_http_and_openapi() {
    let router = Router::with_hoop(inject_depot_trace)
        .push(Router::with_path("orgs/{org_id}/projects").post(create_project));

    let doc = OpenApi::new("mixed-extract", "1.0.0")
        .try_merge_router(&router)
        .expect("mixed single-source extractor must pass strict OpenAPI validation");
    let spec = serde_json::to_value(&doc).unwrap();
    let op = &spec["paths"]["/orgs/{org_id}/projects"]["post"];

    let params = op["parameters"].as_array().unwrap();
    assert_eq!(
        params.len(),
        3,
        "depot and body fields must not appear in parameters: {params:?}"
    );
    assert!(
        params
            .iter()
            .any(|p| p["name"] == "org_id" && p["in"] == "path" && p["required"] == true)
    );
    assert!(
        params
            .iter()
            .any(|p| p["name"] == "page" && p["in"] == "query" && p["required"] == true)
    );
    assert!(
        params
            .iter()
            .any(|p| p["name"] == "dryRun" && p["in"] == "query" && p["required"] == false)
    );
    assert!(!params.iter().any(|p| p["name"] == "traceId"));

    let rb = &op["requestBody"];
    assert_eq!(rb["required"], true);
    let content = rb["content"].as_object().unwrap();
    assert_eq!(content.keys().collect::<Vec<_>>(), ["application/json"]);
    let body_schema = &content["application/json"]["schema"];
    assert_eq!(body_schema["type"], "object");
    let props = body_schema["properties"].as_object().unwrap();
    assert!(props.contains_key("title"));
    assert!(props.contains_key("tags"));
    assert!(props.contains_key("meta"));
    assert!(!props.contains_key("org_id"));
    assert!(!props.contains_key("page"));
    assert!(!props.contains_key("dryRun"));
    assert!(!props.contains_key("traceId"));
    assert_eq!(body_schema["required"], json!(["title", "meta"]));
    assert!(
        !doc.components
            .schemas
            .keys()
            .any(|name| name.contains("CreateProjectInput")),
        "mixed-source Extractible must not register a whole-struct component schema"
    );

    // Run real HTTP requests against the exact same router.
    let service = Service::new(router);

    let mut ok_res = TestClient::post("http://localhost/orgs/42/projects?page=3")
        .json(&json!({
            "title": "Apollo",
            "meta": { "tier": 2 }
        }))
        .send(&service)
        .await;
    assert_eq!(ok_res.status_code, Some(StatusCode::OK));
    assert_eq!(
        ok_res.take_json::<CreateProjectInput>().await.unwrap(),
        CreateProjectInput {
            org_id: 42,
            page: 3,
            dry_run: None,
            trace_id: "trace-xyz-99".to_owned(),
            title: "Apollo".to_owned(),
            tags: Vec::new(),
            meta: ProjectMeta { tier: 2 },
        }
    );

    // Missing required query parameter `page` -> 400.
    let missing_query = TestClient::post("http://localhost/orgs/42/projects")
        .json(&json!({
            "title": "Apollo",
            "meta": { "tier": 2 }
        }))
        .send(&service)
        .await;
    assert_eq!(missing_query.status_code, Some(StatusCode::BAD_REQUEST));

    // Missing required body property `title` -> 400.
    let missing_body_prop = TestClient::post("http://localhost/orgs/42/projects?page=1")
        .json(&json!({
            "meta": { "tier": 2 }
        }))
        .send(&service)
        .await;
    assert_eq!(missing_body_prop.status_code, Some(StatusCode::BAD_REQUEST));
}

fn default_limit() -> u32 {
    25
}

/// Case 2a: Optional / defaulted single-field multi-source fallbacks (`header -> query`, `query ->
/// body`).
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
struct OptionalFallbackInput {
    #[salvo(extract(rename = "x-api-key", source(from = "header"), source(from = "query")))]
    api_key: Option<String>,
    #[salvo(extract(source(from = "query"), source(from = "body", parse = "json")))]
    note: Option<String>,
    #[salvo(extract(source(from = "query"), source(from = "body", parse = "json")))]
    #[serde(default = "default_limit")]
    limit: u32,
}

#[endpoint]
async fn optional_fallback_ep(input: OptionalFallbackInput) -> Json<Value> {
    Json(serde_json::to_value(input).unwrap())
}

/// Case 2b: Required single-field multi-source fallbacks without explicit OpenAPI declaration.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
struct RequiredFallbackUnannotated {
    #[salvo(extract(rename = "x-token", source(from = "header"), source(from = "query")))]
    token: String,
    #[salvo(extract(source(from = "query"), source(from = "body", parse = "json")))]
    tenant: String,
}

#[endpoint]
async fn required_fallback_unannotated_ep(input: RequiredFallbackUnannotated) -> Json<Value> {
    Json(serde_json::to_value(input).unwrap())
}

/// Case 2c: Required multi-source fallbacks resolved via explicit `#[salvo(extract(..., oapi
/// ...))]`.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
struct RequiredFallbackExplicitAttr {
    #[salvo(extract(
        rename = "x-token",
        source(from = "header"),
        source(from = "query"),
        oapi = "explicit"
    ))]
    token: String,
    #[salvo(extract(
        source(from = "depot"),
        source(from = "header"),
        rename = "x-actor",
        oapi(source = "header", required = false)
    ))]
    actor: String,
}

#[endpoint]
async fn required_fallback_explicit_attr_ep(input: RequiredFallbackExplicitAttr) -> Json<Value> {
    Json(serde_json::to_value(input).unwrap())
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
struct ExplicitTenantBody {
    tenant: Option<String>,
}

/// Case 2d: Required multi-source fallbacks resolved via explicit `#[endpoint(parameters(...),
/// request_body = ...)]`.
#[endpoint(
    parameters(
        ("x-token" = Option<String>, Header, description = "Supply token in header or query"),
        ("tenant" = Option<String>, Query, description = "Supply tenant in query or JSON body"),
    ),
    request_body = ExplicitTenantBody
)]
async fn required_fallback_explicit_endpoint_ep(input: RequiredFallbackUnannotated) -> Json<Value> {
    Json(serde_json::to_value(input).unwrap())
}

#[tokio::test]
async fn multi_source_fallbacks_never_mark_all_candidates_required_and_diagnose_unrepresentable_rules()
 {
    // 1. Optional/defaulted fallbacks succeed in strict mode with all candidates optional.
    let opt_router = Router::with_path("optional-fallback").post(optional_fallback_ep);
    let opt_doc = OpenApi::new("opt-fallback", "1.0.0")
        .try_merge_router(&opt_router)
        .expect("optional multi-source fallbacks are accurately representable in OpenAPI");
    let opt_spec = serde_json::to_value(&opt_doc).unwrap();
    let opt_op = &opt_spec["paths"]["/optional-fallback"]["post"];
    let opt_params = opt_op["parameters"].as_array().unwrap();
    assert!(
        opt_params.iter().all(|p| p["required"] == false),
        "no candidate parameter may be marked required: {opt_params:?}"
    );
    assert!(
        opt_params
            .iter()
            .any(|p| p["name"] == "x-api-key" && p["in"] == "header")
    );
    assert!(
        opt_params
            .iter()
            .any(|p| p["name"] == "x-api-key" && p["in"] == "query")
    );
    assert!(
        opt_params
            .iter()
            .any(|p| p["name"] == "note" && p["in"] == "query")
    );
    assert!(
        opt_params
            .iter()
            .any(|p| p["name"] == "limit" && p["in"] == "query")
    );
    assert_eq!(opt_op["requestBody"]["required"], false);
    assert!(
        opt_op["requestBody"]["content"]["application/json"]["schema"]
            .get("required")
            .is_none()
    );

    let opt_service = Service::new(opt_router);
    // Precedence: header wins over query; query wins over JSON body.
    let mut r_precedence =
        TestClient::post("http://localhost/optional-fallback?x-api-key=from-query&note=query-note")
            .add_header("x-api-key", "from-header", true)
            .json(&json!({ "note": "body-note", "limit": 99 }))
            .send(&opt_service)
            .await;
    assert_eq!(r_precedence.status_code, Some(StatusCode::OK));
    assert_eq!(
        r_precedence
            .take_json::<OptionalFallbackInput>()
            .await
            .unwrap(),
        OptionalFallbackInput {
            api_key: Some("from-header".to_owned()),
            note: Some("query-note".to_owned()),
            limit: 99,
        }
    );

    // Omitting everything succeeds with defaults (`None`, `None`, `25`).
    let mut r_empty = TestClient::post("http://localhost/optional-fallback")
        .send(&opt_service)
        .await;
    assert_eq!(r_empty.status_code, Some(StatusCode::OK));
    assert_eq!(
        r_empty.take_json::<OptionalFallbackInput>().await.unwrap(),
        OptionalFallbackInput {
            api_key: None,
            note: None,
            limit: 25,
        }
    );

    // 2. Unannotated required cross-location fallbacks emit diagnostics in strict mode, while
    //    best-effort document still keeps every individual candidate `required: false`.
    let bad_router = Router::with_path("required-fallback").post(required_fallback_unannotated_ep);
    let (best_effort, diagnostics) =
        OpenApi::new("req-fallback", "1.0.0").merge_router_with_diagnostics(&bad_router, "/");
    assert_eq!(
        diagnostics.len(),
        2,
        "expected diagnostics for both `token` and `tenant`: {diagnostics:?}"
    );
    assert!(
        diagnostics
            .iter()
            .all(|d| matches!(d.issue, RouterIssue::UnrepresentableExtraction { .. }))
    );
    assert!(
        OpenApi::new("req-fallback", "1.0.0")
            .try_merge_router(&bad_router)
            .is_err()
    );

    let best_spec = serde_json::to_value(&best_effort).unwrap();
    let best_op = &best_spec["paths"]["/required-fallback"]["post"];
    for p in best_op["parameters"].as_array().unwrap() {
        assert_eq!(
            p["required"], false,
            "fallback candidate must never be marked unconditionally required: {p}"
        );
    }
    assert_eq!(best_op["requestBody"]["required"], false);
    assert!(
        best_op["requestBody"]["content"]["application/json"]["schema"]
            .get("required")
            .is_none()
    );

    // Verify runtime HTTP behavior on `bad_router`: either source satisfies the requirement,
    // while omitting from ALL sources returns 400.
    let req_service = Service::new(bad_router);
    let mut from_hdr_and_body = TestClient::post("http://localhost/required-fallback")
        .add_header("x-token", "hdr-tok", true)
        .json(&json!({ "tenant": "acme" }))
        .send(&req_service)
        .await;
    assert_eq!(from_hdr_and_body.status_code, Some(StatusCode::OK));
    assert_eq!(
        from_hdr_and_body
            .take_json::<RequiredFallbackUnannotated>()
            .await
            .unwrap(),
        RequiredFallbackUnannotated {
            token: "hdr-tok".to_owned(),
            tenant: "acme".to_owned(),
        }
    );

    let mut from_query_only =
        TestClient::post("http://localhost/required-fallback?x-token=qry-tok&tenant=globex")
            .send(&req_service)
            .await;
    assert_eq!(from_query_only.status_code, Some(StatusCode::OK));
    assert_eq!(
        from_query_only
            .take_json::<RequiredFallbackUnannotated>()
            .await
            .unwrap(),
        RequiredFallbackUnannotated {
            token: "qry-tok".to_owned(),
            tenant: "globex".to_owned(),
        }
    );

    let missing_both = TestClient::post("http://localhost/required-fallback")
        .send(&req_service)
        .await;
    assert_eq!(missing_both.status_code, Some(StatusCode::BAD_REQUEST));

    // 3. Explicit declaration resolves the diagnostics in strict `try_merge_router`!
    let explicit_router = Router::new()
        .push(Router::with_path("explicit-attr").post(required_fallback_explicit_attr_ep))
        .push(Router::with_path("explicit-endpoint").post(required_fallback_explicit_endpoint_ep));
    let explicit_doc = OpenApi::new("explicit-fallback", "1.0.0")
        .try_merge_router(&explicit_router)
        .expect("explicitly declared fallbacks must pass strict OpenAPI validation");
    let explicit_spec = serde_json::to_value(&explicit_doc).unwrap();
    let attr_params = explicit_spec["paths"]["/explicit-attr"]["post"]["parameters"]
        .as_array()
        .unwrap();
    assert!(
        attr_params
            .iter()
            .any(|p| p["name"] == "x-actor" && p["in"] == "header" && p["required"] == false)
    );
}

/// Case 3: Renames (`rename_all`, `rename`), aliases (`extract(alias)` + `serde(alias)`),
/// and `#[serde(deny_unknown_fields)]`.
#[derive(
    Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister, ToSchema,
)]
#[salvo(extract(
    default_source(from = "body", parse = "json"),
    rename_all = "camelCase"
))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
struct StrictAliasedCoupon {
    #[salvo(extract(rename = "couponCode", alias = "legacy_code"))]
    #[serde(alias = "code_v1")]
    raw_code: String,
    discount_percent: u32,
    #[salvo(extract(alias = "note_text"))]
    memo_line: Option<String>,
}

#[endpoint]
async fn redeem_coupon(coupon: StrictAliasedCoupon) -> Json<StrictAliasedCoupon> {
    Json(coupon)
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, ToParameters, ToSchema)]
#[salvo(extract(default_source(from = "query"), rename_all = "camelCase"))]
struct ExtractAttrParameters {
    #[salvo(extract(source(from = "header"), rename = "x-client-id"))]
    client_id: String,
    #[salvo(extract(alias = "q"))]
    search_term: Option<String>,
}

#[endpoint]
async fn search_with_to_parameters(params: ExtractAttrParameters) -> Json<ExtractAttrParameters> {
    Json(params)
}

#[tokio::test]
async fn renames_aliases_and_deny_unknown_fields_match_between_http_and_openapi() {
    let router = Router::new()
        .push(Router::with_path("coupons").post(redeem_coupon))
        .push(Router::with_path("search").get(search_with_to_parameters));

    let doc = OpenApi::new("aliases", "1.0.0")
        .try_merge_router(&router)
        .expect("strict merge should succeed for JSON body aliases and ToParameters");
    let spec = serde_json::to_value(&doc).unwrap();

    let body_schema =
        &spec["paths"]["/coupons"]["post"]["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(body_schema["additionalProperties"], false);
    // `salvo(extract(rename_all = "camelCase"))` beats `serde(rename_all = "snake_case")`,
    // and field `salvo(extract(rename = "couponCode"))` beats `rename_all`.
    let props = body_schema["properties"].as_object().unwrap();
    for expected_prop in [
        "couponCode",
        "legacy_code",
        "code_v1",
        "discountPercent",
        "memoLine",
        "note_text",
    ] {
        assert!(
            props.contains_key(expected_prop),
            "missing property `{expected_prop}` in {props:?}"
        );
    }
    // Top-level `required` must ONLY contain non-aliased required field `discountPercent`,
    // while `anyOf` expresses the required disjunction across `couponCode | legacy_code | code_v1`.
    assert_eq!(body_schema["required"], json!(["discountPercent"]));
    assert_eq!(
        body_schema["anyOf"],
        json!([
            { "required": ["couponCode"] },
            { "required": ["legacy_code"] },
            { "required": ["code_v1"] }
        ])
    );

    // Check ToParameters with `#[salvo(extract(...))]` alignment.
    let search_params = spec["paths"]["/search"]["get"]["parameters"]
        .as_array()
        .unwrap();
    assert!(
        search_params
            .iter()
            .any(|p| p["name"] == "x-client-id" && p["in"] == "header" && p["required"] == true)
    );
    assert!(
        search_params
            .iter()
            .any(|p| p["name"] == "searchTerm" && p["in"] == "query" && p["required"] == false)
    );

    // HTTP verification on the exact same router!
    let service = Service::new(router);

    for payload in [
        json!({ "couponCode": "SAVE10", "discountPercent": 10 }),
        json!({ "legacy_code": "SAVE20", "discountPercent": 20, "note_text": "vip" }),
        json!({ "code_v1": "SAVE30", "discountPercent": 30, "memoLine": "promo" }),
    ] {
        let res = TestClient::post("http://localhost/coupons")
            .json(&payload)
            .send(&service)
            .await;
        assert_eq!(
            res.status_code,
            Some(StatusCode::OK),
            "payload should be accepted: {payload}"
        );
    }

    // Missing all aliases of required `raw_code` -> 400.
    let missing_code = TestClient::post("http://localhost/coupons")
        .json(&json!({ "discountPercent": 10 }))
        .send(&service)
        .await;
    assert_eq!(missing_code.status_code, Some(StatusCode::BAD_REQUEST));

    // Unknown property rejected by `deny_unknown_fields` -> 400.
    let unknown_prop = TestClient::post("http://localhost/coupons")
        .json(&json!({
            "couponCode": "SAVE10",
            "discountPercent": 10,
            "unexpectedField": true
        }))
        .send(&service)
        .await;
    assert_eq!(unknown_prop.status_code, Some(StatusCode::BAD_REQUEST));

    // `ToParameters` with `#[salvo(extract(...))]` accepts header + query alias.
    let mut s_res = TestClient::get("http://localhost/search?q=rust")
        .add_header("x-client-id", "cli-7", true)
        .send(&service)
        .await;
    assert_eq!(s_res.status_code, Some(StatusCode::OK));
    assert_eq!(
        s_res.take_json::<ExtractAttrParameters>().await.unwrap(),
        ExtractAttrParameters {
            client_id: "cli-7".to_owned(),
            search_term: Some("rust".to_owned()),
        }
    );
}

fn default_sort_order() -> String {
    "desc".to_owned()
}

/// Case 4: Default values, flattened inherited sources, optional extractors (`Option<T>`),
/// and borrowed `'a` extractors.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
struct InheritedFilterChild {
    keyword: Option<String>,
    #[serde(default)]
    include_archived: bool,
    #[serde(default = "default_sort_order")]
    sort: String,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
#[salvo(extract(default_source(from = "query")))]
struct FlattenedQueryWithDefaults {
    #[salvo(extract(flatten))]
    filter: InheritedFilterChild,
}

#[derive(Debug, Deserialize, ToParameters)]
struct PageCursorParams {
    cursor: String,
}

#[derive(Debug, Deserialize, Extractible, EndpointArgRegister)]
#[salvo(extract(default_source(from = "query")))]
struct BorrowedTerm<'a> {
    #[serde(borrow)]
    term: &'a str,
}

#[endpoint]
async fn list_with_defaults_and_optional_arg(
    base: FlattenedQueryWithDefaults,
    cursor: Option<PageCursorParams>,
) -> Json<Value> {
    Json(json!({
        "base": base,
        "cursor": cursor.map(|c| c.cursor),
    }))
}

#[endpoint]
async fn borrowed_search_ep(input: BorrowedTerm<'_>) -> String {
    input.term.to_owned()
}

#[tokio::test]
async fn defaults_flattened_inheritance_option_wrappers_and_borrowed_extractors_align() {
    let router = Router::new()
        .push(Router::with_path("items").get(list_with_defaults_and_optional_arg))
        .push(Router::with_path("borrowed").get(borrowed_search_ep));

    let doc = OpenApi::new("defaults", "1.0.0")
        .try_merge_router(&router)
        .expect("defaults and Option<T: EndpointArgRegister> must pass strict merge");
    let spec = serde_json::to_value(&doc).unwrap();

    let item_params = spec["paths"]["/items"]["get"]["parameters"]
        .as_array()
        .unwrap();
    assert_eq!(item_params.len(), 4);
    for p in item_params {
        assert_eq!(
            p["required"], false,
            "every parameter on `/items` (including Option<PageCursorParams>) must be optional: {p}"
        );
    }

    let borrowed_params = spec["paths"]["/borrowed"]["get"]["parameters"]
        .as_array()
        .unwrap();
    assert_eq!(borrowed_params.len(), 1);
    assert_eq!(borrowed_params[0]["name"], "term");
    assert_eq!(borrowed_params[0]["required"], true);

    let service = Service::new(router);
    let mut r_defaults = TestClient::get("http://localhost/items")
        .send(&service)
        .await;
    assert_eq!(r_defaults.status_code, Some(StatusCode::OK));
    assert_eq!(
        r_defaults.take_json::<Value>().await.unwrap(),
        json!({
            "base": {
                "filter": {
                    "keyword": null,
                    "include_archived": false,
                    "sort": "desc"
                }
            },
            "cursor": null
        })
    );

    let mut r_with_cursor =
        TestClient::get("http://localhost/items?cursor=abc&include_archived=true")
            .send(&service)
            .await;
    assert_eq!(r_with_cursor.status_code, Some(StatusCode::OK));
    assert_eq!(
        r_with_cursor.take_json::<Value>().await.unwrap(),
        json!({
            "base": {
                "filter": {
                    "keyword": null,
                    "include_archived": true,
                    "sort": "desc"
                }
            },
            "cursor": "abc"
        })
    );

    let mut r_borrowed = TestClient::get("http://localhost/borrowed?term=salvo")
        .send(&service)
        .await;
    assert_eq!(r_borrowed.status_code, Some(StatusCode::OK));
    assert_eq!(r_borrowed.take_string().await.unwrap(), "salvo");
}

/// Case 5: Anonymous wildcards (`/{**}`), named wildcards (`/{**rest}`), `.oapi_skip()`,
/// and normalized same-method path collisions (`/items/{id:num}` vs `/items/{slug}`) tested
/// under both HTTP requests and OpenAPI generation.
#[derive(Debug, Deserialize, Extractible, EndpointArgRegister)]
struct WildcardFileReq {
    #[salvo(extract(source(from = "param")))]
    rest: String,
    #[salvo(extract(source(from = "query")))]
    download: Option<bool>,
}

#[endpoint]
async fn read_wildcard_file(req: WildcardFileReq) -> String {
    format!("{}:{}", req.rest, req.download.unwrap_or(false))
}

#[endpoint]
async fn anon_catch_all() -> &'static str {
    "catch-all"
}

#[endpoint]
async fn item_by_numeric_id(id: PathParam<u64>) -> String {
    format!("num:{}", id.into_inner())
}

#[endpoint]
async fn item_by_slug(slug: PathParam<String>) -> String {
    format!("slug:{}", slug.into_inner())
}

#[tokio::test]
async fn wildcards_oapi_skip_and_collisions_match_runtime_routing_and_strict_openapi() {
    // Clean router: named `{**rest}` + `.oapi_skip()` on anonymous `{**}`.
    let clean_router = Router::new()
        .push(Router::with_path("blobs/{**rest}").get(read_wildcard_file))
        .push(
            Router::with_path("fallback/{**}")
                .oapi_skip()
                .get(anon_catch_all),
        );

    let doc = OpenApi::new("wildcards", "1.0.0")
        .try_merge_router(&clean_router)
        .expect("named wildcard + oapi_skip anonymous wildcard must pass strict merge");
    let spec = serde_json::to_value(&doc).unwrap();
    assert_eq!(
        spec["paths"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["/blobs/{rest}"]
    );

    let service = Service::new(clean_router);
    let mut r_blob = TestClient::get("http://localhost/blobs/dir/sub/readme.md?download=true")
        .send(&service)
        .await;
    assert_eq!(r_blob.status_code, Some(StatusCode::OK));
    assert_eq!(
        r_blob.take_string().await.unwrap(),
        "dir/sub/readme.md:true"
    );

    let mut r_fallback = TestClient::get("http://localhost/fallback/any/deep/path")
        .send(&service)
        .await;
    assert_eq!(r_fallback.status_code, Some(StatusCode::OK));
    assert_eq!(r_fallback.take_string().await.unwrap(), "catch-all");

    // Unskipped anonymous wildcard + colliding normalized same-method templates:
    // HTTP router still dispatches `:num` vs `{slug}` and `{**}`, while strict OpenAPI
    // accurately rejects both with location-carrying diagnostics!
    let strict_err_router = Router::new()
        .push(Router::with_path("items/{id:num}").get(item_by_numeric_id))
        .push(Router::with_path("items/{slug}").get(item_by_slug))
        .push(Router::with_path("raw/{**}").get(anon_catch_all));

    let err_diagnostics = OpenApi::new("strict-errors", "1.0.0")
        .try_merge_router(&strict_err_router)
        .expect_err("unskipped anonymous wildcard and same-method template collision must fail");
    assert!(err_diagnostics.iter().any(|d| matches!(
        &d.issue,
        RouterIssue::PathCollision {
            existing_path,
            conflicting_path,
            same_method: true,
            ..
        } if existing_path == "/items/{id}" && conflicting_path == "/items/{slug}"
    )));
    assert!(err_diagnostics.iter().any(|d| matches!(
        &d.issue,
        RouterIssue::AnonymousWildcard { capture, route, .. }
            if capture == "{**}" && route == "raw/{**}"
    )));

    let err_service = Service::new(strict_err_router);
    let mut r_num = TestClient::get("http://localhost/items/123")
        .send(&err_service)
        .await;
    assert_eq!(r_num.take_string().await.unwrap(), "num:123");
    let mut r_slug = TestClient::get("http://localhost/items/featured")
        .send(&err_service)
        .await;
    assert_eq!(r_slug.take_string().await.unwrap(), "slug:featured");
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
#[salvo(extract(default_source(from = "body", parse = "json")))]
#[serde(deny_unknown_fields)]
struct DualAliasedRequiredBody {
    #[salvo(extract(alias = "uid"))]
    user_id: u64,
    #[serde(alias = "org")]
    tenant_id: String,
    plain_req: bool,
}

#[endpoint]
async fn dual_aliased_ep(body: DualAliasedRequiredBody) -> Json<Value> {
    Json(serde_json::to_value(body).unwrap())
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
struct ParamQueryFallbackExplicit {
    #[salvo(extract(source(from = "param"), source(from = "query"), oapi = "explicit"))]
    user_id: u64,
}

#[endpoint]
async fn feed_ep(input: ParamQueryFallbackExplicit) -> String {
    input.user_id.to_string()
}

#[derive(Debug, Deserialize, Extractible, EndpointArgRegister)]
struct AliasedRequiredQueryUnannotated {
    #[salvo(extract(source(from = "query"), alias = "q"))]
    query: String,
}

#[endpoint]
async fn aliased_query_unannotated_ep(input: AliasedRequiredQueryUnannotated) -> String {
    input.query
}

#[derive(Debug, Deserialize, Extractible, EndpointArgRegister)]
struct OrphanFieldInput {
    orphan: Option<String>,
}

#[endpoint]
async fn orphan_field_ep(input: OrphanFieldInput) -> String {
    input.orphan.unwrap_or_default()
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
#[salvo(extract(default_source(from = "body", parse = "multimap")))]
struct FormOnlyInput {
    username: String,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Extractible, EndpointArgRegister)]
#[salvo(extract(default_source(from = "body", parse = "json")))]
struct GenericEnvelope<T = String> {
    payload: T,
}

#[endpoint]
async fn form_and_optional_generic_ep(form: Option<FormOnlyInput>) -> Json<Value> {
    Json(serde_json::to_value(form).unwrap())
}

#[endpoint]
async fn generic_envelope_ep(env: GenericEnvelope<u32>) -> String {
    env.payload.to_string()
}

#[tokio::test]
async fn adversarial_edge_cases_dual_aliases_param_fallback_orphan_form_and_generics() {
    // 1. Dual aliased required JSON body fields -> `allOf` of two `anyOf` clauses + top-level
    //    `plain_req`.
    let dual_router = Router::with_path("dual").post(dual_aliased_ep);
    let dual_doc = OpenApi::new("dual", "1.0.0")
        .try_merge_router(&dual_router)
        .expect("dual aliased JSON body must pass strict validation");
    let dual_spec = serde_json::to_value(&dual_doc).unwrap();
    let dual_schema = &dual_spec["paths"]["/dual"]["post"]["requestBody"]["content"]["application/json"]
        ["schema"];
    assert_eq!(dual_schema["required"], json!(["plain_req"]));
    assert_eq!(
        dual_schema["allOf"],
        json!([
            { "anyOf": [{ "required": ["user_id"] }, { "required": ["uid"] }] },
            { "anyOf": [{ "required": ["tenant_id"] }, { "required": ["org"] }] }
        ])
    );

    let dual_svc = Service::new(dual_router);
    let ok_combo = TestClient::post("http://localhost/dual")
        .json(&json!({ "uid": 9, "org": "acme", "plain_req": true }))
        .send(&dual_svc)
        .await;
    assert_eq!(ok_combo.status_code, Some(StatusCode::OK));
    let missing_second = TestClient::post("http://localhost/dual")
        .json(&json!({ "uid": 9, "plain_req": true }))
        .send(&dual_svc)
        .await;
    assert_eq!(missing_second.status_code, Some(StatusCode::BAD_REQUEST));

    // 2. Explicit `param -> query` fallback mounted BOTH with `{user_id}` and without `{user_id}`!
    let feed_router = Router::new()
        .push(Router::with_path("users/{user_id}/feed").get(feed_ep))
        .push(Router::with_path("feed").get(feed_ep));
    let feed_doc = OpenApi::new("feed", "1.0.0")
        .try_merge_router(&feed_router)
        .expect("explicit param->query fallback should adapt cleanly to both route templates");
    let feed_spec = serde_json::to_value(&feed_doc).unwrap();
    let with_path_params = feed_spec["paths"]["/users/{user_id}/feed"]["get"]["parameters"]
        .as_array()
        .unwrap();
    assert!(
        with_path_params
            .iter()
            .any(|p| p["name"] == "user_id" && p["in"] == "path" && p["required"] == true)
    );
    assert!(
        with_path_params
            .iter()
            .any(|p| p["name"] == "user_id" && p["in"] == "query" && p["required"] == false)
    );
    let query_only_params = feed_spec["paths"]["/feed"]["get"]["parameters"]
        .as_array()
        .unwrap();
    assert_eq!(query_only_params.len(), 1);
    assert_eq!(query_only_params[0]["in"], "query");
    assert_eq!(query_only_params[0]["required"], false);

    let feed_svc = Service::new(feed_router);
    let mut r1 = TestClient::get("http://localhost/users/77/feed")
        .send(&feed_svc)
        .await;
    assert_eq!(r1.take_string().await.unwrap(), "77");
    let mut r2 = TestClient::get("http://localhost/feed?user_id=88")
        .send(&feed_svc)
        .await;
    assert_eq!(r2.take_string().await.unwrap(), "88");

    // 3. Unannotated required query alias & orphan sourceless field emit
    //    `UnrepresentableExtraction`.
    let diag_router = Router::new()
        .push(Router::with_path("aliased-q").get(aliased_query_unannotated_ep))
        .push(Router::with_path("orphan").get(orphan_field_ep));
    let (_, diags) =
        OpenApi::new("diags", "1.0.0").merge_router_with_diagnostics(&diag_router, "/");
    assert_eq!(diags.len(), 2, "{diags:?}");
    assert!(
        diags
            .iter()
            .all(|d| matches!(d.issue, RouterIssue::UnrepresentableExtraction { .. }))
    );

    // 4. `MultiMap` form-only body (`Option<FormOnlyInput>`) + generic `GenericEnvelope<u32>`.
    let misc_router = Router::new()
        .push(Router::with_path("form-only").post(form_and_optional_generic_ep))
        .push(Router::with_path("generic").post(generic_envelope_ep));
    let misc_doc = OpenApi::new("misc", "1.0.0")
        .try_merge_router(&misc_router)
        .expect("form-only optional extractor and generic extractor must pass strict merge");
    let misc_spec = serde_json::to_value(&misc_doc).unwrap();
    let form_rb = &misc_spec["paths"]["/form-only"]["post"]["requestBody"];
    assert_eq!(form_rb["required"], false);
    assert!(
        form_rb["content"]
            .get("application/x-www-form-urlencoded")
            .is_some()
    );
    assert!(form_rb["content"].get("application/json").is_none());
    assert_eq!(
        misc_spec["paths"]["/generic"]["post"]["requestBody"]["content"]["application/json"]["schema"]
            ["properties"]["payload"]["type"],
        "integer"
    );

    let misc_svc = Service::new(misc_router);
    let mut r_form = TestClient::post("http://localhost/form-only")
        .add_header("content-type", "application/x-www-form-urlencoded", true)
        .body("username=alice")
        .send(&misc_svc)
        .await;
    assert_eq!(
        r_form.take_json::<Value>().await.unwrap(),
        json!({ "username": "alice" })
    );
    let mut r_gen = TestClient::post("http://localhost/generic")
        .json(&json!({ "payload": 404 }))
        .send(&misc_svc)
        .await;
    assert_eq!(r_gen.take_string().await.unwrap(), "404");
}
