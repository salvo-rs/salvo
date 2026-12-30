#![allow(missing_docs)]
//! Benchmarks for OpenAPI schema registration, router introspection, and document merging.
//!
//! Covers `OpenApi::merge_router` across multi-endpoint routers with nested schemas,
//! generic response wrappers, tagged enums, and `ToParameters` extractors, as well as
//! `OpenApi::merge`, `OpenApi::nest`, and JSON serialization of merged documents.
//!
//! Run with `cargo bench -p salvo-oapi --bench openapi_merge`.

use std::collections::BTreeMap;
use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use salvo_core::prelude::*;
use salvo_oapi::extract::{HeaderParam, JsonBody, PathParam, QueryParam};
use salvo_oapi::{OpenApi, Tag, ToParameters, ToSchema, endpoint};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum AccountRole {
    Owner,
    Admin,
    Member,
    Auditor,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum OrderState {
    Draft,
    Submitted {
        submitted_by: String,
    },
    Fulfilled {
        carrier: String,
        tracking_code: String,
    },
    Cancelled {
        reason: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
struct PostalAddress {
    line1: String,
    line2: Option<String>,
    city: String,
    region: String,
    postal_code: String,
    country_code: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
struct AccountSummary {
    id: u64,
    handle: String,
    email: String,
    role: AccountRole,
    billing_address: PostalAddress,
    labels: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
struct UpsertAccountRequest {
    handle: String,
    email: String,
    role: AccountRole,
    billing_address: PostalAddress,
    labels: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
struct OrderItemSchema {
    sku: String,
    title: String,
    quantity: u32,
    unit_price_cents: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
struct OrderDocument {
    id: u64,
    customer: AccountSummary,
    state: OrderState,
    items: Vec<OrderItemSchema>,
    attributes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
struct CreateOrderRequest {
    customer_id: u64,
    shipping_address: PostalAddress,
    items: Vec<OrderItemSchema>,
    attributes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
struct PaginatedList<T: ToSchema + 'static> {
    items: Vec<T>,
    next_cursor: Option<String>,
    total_count: u64,
}

#[derive(Debug, Deserialize, ToParameters)]
#[salvo(parameters(default_parameter_in = Query))]
struct ListPagination {
    cursor: Option<String>,
    limit: Option<u32>,
    sort: Option<String>,
    include_archived: Option<bool>,
}

#[derive(Debug, Deserialize, ToParameters)]
#[salvo(parameters(default_parameter_in = Query))]
struct TenantOrderQuery {
    #[salvo(parameter(parameter_in = Path))]
    tenant_id: String,
    state: Option<String>,
    min_total_cents: Option<u64>,
    sku: Vec<String>,
}

#[endpoint(
    tags("accounts"),
    parameters(ListPagination),
    responses((status_code = 200, description = "Paginated accounts"))
)]
async fn list_accounts(
    tenant_id: PathParam<String>,
    pagination: ListPagination,
    trace_id: HeaderParam<String, false>,
) -> Json<PaginatedList<AccountSummary>> {
    let ListPagination {
        cursor,
        limit,
        sort,
        include_archived,
    } = pagination;
    let _ = (tenant_id, cursor, limit, sort, include_archived, trace_id);
    Json(PaginatedList {
        items: Vec::new(),
        next_cursor: None,
        total_count: 0,
    })
}

#[endpoint(
    tags("accounts"),
    responses(
        (status_code = 201, description = "Created account"),
        (status_code = 409, description = "Handle conflict")
    )
)]
async fn create_account(
    tenant_id: PathParam<String>,
    idempotency_key: HeaderParam<String, false>,
    payload: JsonBody<UpsertAccountRequest>,
) -> Json<AccountSummary> {
    let req = payload.into_inner();
    let _ = (tenant_id, idempotency_key);
    Json(AccountSummary {
        id: 1,
        handle: req.handle,
        email: req.email,
        role: req.role,
        billing_address: req.billing_address,
        labels: req.labels,
    })
}

#[endpoint(tags("accounts"))]
async fn get_account(
    tenant_id: PathParam<String>,
    account_id: PathParam<u64>,
) -> Json<AccountSummary> {
    let _ = (tenant_id, account_id);
    Json(AccountSummary {
        id: 1,
        handle: "demo".to_owned(),
        email: "demo@example.com".to_owned(),
        role: AccountRole::Member,
        billing_address: PostalAddress {
            line1: "1 Main St".to_owned(),
            line2: None,
            city: "Austin".to_owned(),
            region: "TX".to_owned(),
            postal_code: "78701".to_owned(),
            country_code: "US".to_owned(),
        },
        labels: Vec::new(),
    })
}

#[endpoint(tags("accounts"))]
async fn update_account(
    tenant_id: PathParam<String>,
    account_id: PathParam<u64>,
    payload: JsonBody<UpsertAccountRequest>,
) -> Json<AccountSummary> {
    let req = payload.into_inner();
    let _ = tenant_id;
    Json(AccountSummary {
        id: account_id.into_inner(),
        handle: req.handle,
        email: req.email,
        role: req.role,
        billing_address: req.billing_address,
        labels: req.labels,
    })
}

#[endpoint(
    tags("accounts"),
    responses((status_code = 204, description = "Deleted account"))
)]
async fn delete_account(
    tenant_id: PathParam<String>,
    account_id: PathParam<u64>,
    hard_delete: QueryParam<bool, false>,
) -> StatusCode {
    let _ = (tenant_id, account_id, hard_delete);
    StatusCode::NO_CONTENT
}

#[endpoint(
    tags("orders"),
    parameters(TenantOrderQuery, ListPagination),
    responses((status_code = 200, description = "Paginated orders"))
)]
async fn list_orders(
    filter: TenantOrderQuery,
    pagination: ListPagination,
) -> Json<PaginatedList<OrderDocument>> {
    let TenantOrderQuery {
        tenant_id,
        state,
        min_total_cents,
        sku,
    } = filter;
    let _ = (tenant_id, state, min_total_cents, sku, pagination);
    Json(PaginatedList {
        items: Vec::new(),
        next_cursor: None,
        total_count: 0,
    })
}

#[endpoint(
    tags("orders"),
    responses((status_code = 201, description = "Created order"))
)]
async fn create_order(
    tenant_id: PathParam<String>,
    payload: JsonBody<CreateOrderRequest>,
) -> Json<OrderDocument> {
    let req = payload.into_inner();
    let _ = tenant_id;
    Json(OrderDocument {
        id: 100,
        customer: AccountSummary {
            id: req.customer_id,
            handle: "buyer".to_owned(),
            email: "buyer@example.com".to_owned(),
            role: AccountRole::Member,
            billing_address: req.shipping_address,
            labels: Vec::new(),
        },
        state: OrderState::Draft,
        items: req.items,
        attributes: req.attributes,
    })
}

#[endpoint(tags("orders"))]
async fn get_order(tenant_id: PathParam<String>, order_id: PathParam<u64>) -> Json<OrderDocument> {
    let _ = (tenant_id, order_id);
    Json(OrderDocument {
        id: 100,
        customer: AccountSummary {
            id: 1,
            handle: "buyer".to_owned(),
            email: "buyer@example.com".to_owned(),
            role: AccountRole::Member,
            billing_address: PostalAddress {
                line1: "1 Main St".to_owned(),
                line2: None,
                city: "Austin".to_owned(),
                region: "TX".to_owned(),
                postal_code: "78701".to_owned(),
                country_code: "US".to_owned(),
            },
            labels: Vec::new(),
        },
        state: OrderState::Draft,
        items: Vec::new(),
        attributes: BTreeMap::new(),
    })
}

#[endpoint(
    tags("orders"),
    responses((status_code = 200, description = "Cancelled order"))
)]
async fn cancel_order(
    tenant_id: PathParam<String>,
    order_id: PathParam<u64>,
    reason: QueryParam<String, false>,
) -> StatusCode {
    let _ = (tenant_id, order_id, reason);
    StatusCode::OK
}

fn accounts_subrouter(prefix: &str) -> Router {
    Router::with_path(format!("{prefix}/tenants/{{tenant_id}}/accounts"))
        .get(list_accounts)
        .post(create_account)
        .push(
            Router::with_path("{account_id}")
                .get(get_account)
                .put(update_account)
                .delete(delete_account),
        )
}

fn orders_subrouter(prefix: &str) -> Router {
    Router::with_path(format!("{prefix}/tenants/{{tenant_id}}/orders"))
        .get(list_orders)
        .post(create_order)
        .push(
            Router::with_path("{order_id}")
                .get(get_order)
                .push(Router::with_path("cancel").post(cancel_order)),
        )
}

fn build_domain_router(prefix: &str) -> Router {
    Router::new()
        .push(accounts_subrouter(prefix))
        .push(orders_subrouter(prefix))
}

fn build_multi_module_router(module_count: usize) -> Router {
    let mut root = Router::new();
    for idx in 0..module_count {
        root = root.push(build_domain_router(&format!("api/v1/mod-{idx:02}")));
    }
    root
}

fn bench_merge_router_domain(c: &mut Criterion) {
    let router = build_domain_router("api/v1");
    c.bench_function("openapi/merge_router_9_endpoints", |b| {
        b.iter(|| {
            let doc = OpenApi::new("commerce-api", "1.0.0")
                .tags([Tag::new("accounts"), Tag::new("orders")])
                .merge_router(black_box(&router));
            assert_eq!(doc.paths.len(), 5);
            assert!(!doc.components.schemas.is_empty());
            black_box(doc);
        });
    });
}

fn bench_merge_router_large(c: &mut Criterion) {
    // 6 modules * 9 endpoints = 54 endpoints with repeated handler operationId deduplication.
    let router = build_multi_module_router(6);
    c.bench_function("openapi/merge_router_54_endpoints", |b| {
        b.iter(|| {
            let doc = OpenApi::new("platform-api", "1.0.0")
                .tags([Tag::new("accounts"), Tag::new("orders")])
                .merge_router(black_box(&router));
            assert_eq!(doc.paths.len(), 30);
            black_box(doc);
        });
    });
}

fn bench_merge_documents(c: &mut Criterion) {
    let accounts_router = accounts_subrouter("api/v1");
    let orders_router = orders_subrouter("api/v1");
    let accounts_doc = OpenApi::new("accounts-api", "1.0.0")
        .tags([Tag::new("accounts")])
        .merge_router(&accounts_router);
    let orders_doc = OpenApi::new("orders-api", "1.0.0")
        .tags([Tag::new("orders")])
        .merge_router(&orders_router);

    c.bench_function("openapi/merge_documents", |b| {
        b.iter(|| {
            let merged = black_box(accounts_doc.clone()).merge(black_box(orders_doc.clone()));
            assert_eq!(merged.paths.len(), 5);
            assert_eq!(merged.tags.len(), 2);
            black_box(merged);
        });
    });
}

fn bench_nest_subdocuments(c: &mut Criterion) {
    let sub_docs: Vec<(String, OpenApi)> = (0..4)
        .map(|idx| {
            let router = build_domain_router("");
            let doc = OpenApi::new(format!("service-{idx}"), "1.0.0").merge_router(&router);
            (format!("/services/svc-{idx}"), doc)
        })
        .collect();

    c.bench_function("openapi/nest_4_subdocuments", |b| {
        b.iter(|| {
            let mut root = OpenApi::new("gateway-api", "1.0.0");
            for (prefix, sub) in &sub_docs {
                root = root.nest(prefix.as_str(), black_box(sub.clone()));
            }
            assert_eq!(root.paths.len(), 20);
            black_box(root);
        });
    });
}

fn bench_serialize_merged_json(c: &mut Criterion) {
    let router = build_multi_module_router(6);
    let doc = OpenApi::new("platform-api", "1.0.0")
        .tags([Tag::new("accounts"), Tag::new("orders")])
        .merge_router(&router);

    c.bench_function("openapi/to_json_54_endpoints", |b| {
        b.iter(|| {
            let json = black_box(&doc).to_json().expect("serialize OpenAPI JSON");
            assert!(json.len() > 4096);
            black_box(json);
        });
    });
}

fn benches(c: &mut Criterion) {
    bench_merge_router_domain(c);
    bench_merge_router_large(c);
    bench_merge_documents(c);
    bench_nest_subdocuments(c);
    bench_serialize_merged_json(c);
}

criterion_group!(openapi_merge, benches);
criterion_main!(openapi_merge);
