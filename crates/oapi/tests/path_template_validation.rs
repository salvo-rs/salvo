#![allow(clippy::unwrap_used)]
//! Strict OpenAPI path template validation, anonymous wildcard diagnostics,
//! `.oapi_skip()` / `#[endpoint(skip)]`, `$ref` path parameter checks, and collision detection.

use salvo_core::http::StatusCode;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_oapi::extract::PathParam;
use salvo_oapi::{
    Components, OpenApi, Operation, Parameter, ParameterIn, PathItem, PathItemType, Ref, Required,
    RouterExt, RouterIssue, endpoint,
};

#[endpoint]
async fn noop_endpoint() -> &'static str {
    "ok"
}

#[endpoint]
async fn by_id(id: PathParam<u64>) -> String {
    id.into_inner().to_string()
}

#[endpoint]
async fn by_name(name: PathParam<String>) -> String {
    name.into_inner()
}

#[endpoint]
async fn by_rest(rest: PathParam<String>) -> String {
    rest.into_inner()
}

#[test]
fn anonymous_wildcards_report_route_provenance_and_never_emit_invalid_paths() {
    for raw_wildcard in ["{**}", "{*+}", "{*?}", "{*}", r"{**|public/.*}"] {
        let route_segment = format!("files/{raw_wildcard}");
        let router =
            Router::with_path("api").push(Router::with_path(&route_segment).get(noop_endpoint));

        let (best_effort, diagnostics) =
            OpenApi::new("api", "1.0.0").merge_router_with_diagnostics(&router, "/");
        assert!(
            best_effort.paths.is_empty(),
            "anonymous wildcard `{raw_wildcard}` must never enter OpenApi.paths: {:?}",
            best_effort.paths.keys().collect::<Vec<_>>()
        );
        assert_eq!(diagnostics.len(), 1, "{raw_wildcard}");
        match &diagnostics[0].issue {
            RouterIssue::AnonymousWildcard {
                capture,
                route,
                method,
            } => {
                assert!(capture.starts_with("{*"), "unexpected capture: {capture}");
                assert_eq!(route, &format!("api -> {route_segment}"));
                assert_eq!(method.as_deref(), Some("GET"));
            }
            other => panic!("expected AnonymousWildcard for `{raw_wildcard}`, got {other:?}"),
        }
        let msg = diagnostics[0].to_string();
        assert!(
            msg.contains("oapi_skip") && msg.contains("{**rest}"),
            "diagnostic should explain how to fix or exclude: {msg}"
        );

        assert!(
            OpenApi::new("api", "1.0.0")
                .try_merge_router(&router)
                .is_err()
        );
    }
}

#[tokio::test]
async fn oapi_skip_and_endpoint_skip_and_plain_handlers_exclude_catch_all_cleanly() {
    struct InternalOnlyPayload(String);

    impl Writer for InternalOnlyPayload {
        async fn write(self, _req: &mut Request, _depot: &mut Depot, res: &mut Response) {
            res.render(self.0);
        }
    }

    #[endpoint(skip)]
    async fn skipped_endpoint() -> InternalOnlyPayload {
        InternalOnlyPayload("skipped-ep".to_owned())
    }

    #[handler]
    async fn static_fallback() -> &'static str {
        "static-handler"
    }

    let router = Router::new()
        .push(Router::with_path("files/{**rest}").get(by_rest))
        .push(Router::with_path("internal/{**}").get(skipped_endpoint))
        .push(
            Router::with_path("admin")
                .oapi_skip()
                .push(Router::with_path("{**}").get(noop_endpoint)),
        )
        .push(Router::with_path("assets/{**}").get(static_fallback));
    #[cfg(feature = "swagger-ui")]
    let router =
        router.push(salvo_oapi::swagger_ui::SwaggerUi::new("/openapi.json").into_router("docs"));

    let doc = OpenApi::new("clean api", "1.0.0")
        .try_merge_router(&router)
        .expect(
            "strict merge should succeed when anonymous wildcards are skipped or non-endpoints",
        );
    assert_eq!(
        doc.paths.keys().map(String::as_str).collect::<Vec<_>>(),
        ["/files/{rest}"]
    );

    // Runtime HTTP routing still serves every route, including skipped ones!
    let service = Service::new(router);
    let mut r1 = TestClient::get("http://localhost/files/a/b/c.txt")
        .send(&service)
        .await;
    assert_eq!(r1.status_code, Some(StatusCode::OK));
    assert_eq!(r1.take_string().await.unwrap(), "a/b/c.txt");

    let mut r2 = TestClient::get("http://localhost/internal/anything/here")
        .send(&service)
        .await;
    assert_eq!(r2.status_code, Some(StatusCode::OK));
    assert_eq!(r2.take_string().await.unwrap(), "skipped-ep");

    let mut r3 = TestClient::get("http://localhost/admin/secret/panel")
        .send(&service)
        .await;
    assert_eq!(r3.status_code, Some(StatusCode::OK));
    assert_eq!(r3.take_string().await.unwrap(), "ok");
}

#[test]
fn invalid_path_filters_and_template_violations_are_rejected_in_strict_mode() {
    // 1. Invalid Salvo PathFilter (non-final wildcard, unknown wisp, unclosed brace).
    for bad_pattern in ["/a/{*+rest}/b", "/posts/{id:unknown_wisp}", "/posts/{id"] {
        let router = Router::with_path(bad_pattern).get(by_id);
        let errs = OpenApi::new("api", "1.0.0")
            .try_merge_router(&router)
            .unwrap_err();
        assert_eq!(errs.len(), 1, "{bad_pattern}");
        assert!(
            matches!(errs[0].issue, RouterIssue::InvalidPathTemplate { .. }),
            "expected InvalidPathTemplate for `{bad_pattern}`, got {:?}",
            errs[0].issue
        );
    }

    // 2. Duplicate `{id}` parameter name across parent and child routers.
    let dup_param_router =
        Router::with_path("orgs/{id}").push(Router::with_path("members/{id}").get(by_id));
    let errs = OpenApi::new("api", "1.0.0")
        .try_merge_router(&dup_param_router)
        .unwrap_err();
    assert!(
        matches!(
            &errs[0].issue,
            RouterIssue::InvalidPathTemplate { reason, .. } if reason.contains("duplicate")
        ),
        "expected duplicate parameter diagnostic, got {errs:?}"
    );

    // 3. Child path segment following an ancestor tail wildcard.
    let after_wild_router =
        Router::with_path("files/{**rest}").push(Router::with_path("more").get(by_rest));
    let errs = OpenApi::new("api", "1.0.0")
        .try_merge_router(&after_wild_router)
        .unwrap_err();
    assert!(
        matches!(
            &errs[0].issue,
            RouterIssue::InvalidPathTemplate { reason, .. } if reason.contains("wildcard")
        ),
        "expected segment-after-wildcard diagnostic, got {errs:?}"
    );

    // 4. Base path not starting with `/`.
    let rel_router = Router::with_path("items").get(noop_endpoint);
    let (_, errs) = OpenApi::new("api", "1.0.0").merge_router_with_diagnostics(&rel_router, "v1");
    assert!(
        matches!(
            &errs[0].issue,
            RouterIssue::InvalidPathTemplate { reason, .. } if reason.contains("must start with `/`")
        ),
        "expected leading-slash diagnostic, got {errs:?}"
    );
}

#[test]
fn component_parameter_refs_are_resolved_for_path_validation() {
    let router = Router::with_path("pets/{id}").get(noop_endpoint);

    // Valid `$ref` to a required `in: path` component parameter passes strict validation.
    let valid_doc = OpenApi::new("api", "1.0.0")
        .components(
            Components::new().add_parameter(
                "PetId",
                Parameter::new("id")
                    .location(ParameterIn::Path)
                    .required(Required::True),
            ),
        )
        .add_path(
            "/pets/{id}",
            PathItem::default().parameters([Ref::new("#/components/parameters/PetId")]),
        )
        .try_merge_router(&router)
        .expect("referenced path parameter should satisfy strict check");
    assert!(
        valid_doc.paths["/pets/{id}"]
            .operations
            .contains_key(&PathItemType::Get)
    );

    // Deserialized component path parameter with `required: false` is flagged as
    // `OptionalPathParameter`.
    let bad_param: Parameter = serde_json::from_value(serde_json::json!({
        "name": "id",
        "in": "path",
        "required": false,
        "schema": { "type": "string" }
    }))
    .unwrap();
    let errs = OpenApi::new("api", "1.0.0")
        .components(Components::new().add_parameter("OptionalPetId", bad_param))
        .add_path(
            "/pets/{id}",
            PathItem::default().parameters([Ref::new("#/components/parameters/OptionalPetId")]),
        )
        .try_merge_router(&router)
        .unwrap_err();
    assert_eq!(
        errs[0].issue,
        RouterIssue::OptionalPathParameter("id".to_owned())
    );
}

#[test]
fn normalized_path_collisions_are_detected_while_compatible_methods_merge() {
    #[endpoint]
    async fn by_a(a: PathParam<String>) -> String {
        a.into_inner()
    }
    #[endpoint]
    async fn by_b(b: PathParam<String>) -> String {
        b.into_inner()
    }

    // 1. Same method, different parameter names / constraints (`GET /pets/{id:num}` vs `GET
    //    /pets/{name}`).
    let same_method_param_collision = Router::new()
        .push(Router::with_path("pets/{id:num}").get(by_id))
        .push(Router::with_path("pets/{name}").get(by_name));
    let errs = OpenApi::new("api", "1.0.0")
        .try_merge_router(&same_method_param_collision)
        .unwrap_err();
    assert_eq!(
        errs[0].issue,
        RouterIssue::PathCollision {
            existing_path: "/pets/{id}".to_owned(),
            conflicting_path: "/pets/{name}".to_owned(),
            method: "GET".to_owned(),
            same_method: true,
        }
    );

    // 2. Same method, wildcard variants (`GET /files/{**a}` vs `GET /files/{*+b}`).
    let wildcard_collision = Router::new()
        .push(Router::with_path("files/{**a}").get(by_a))
        .push(Router::with_path("files/{*+b}").get(by_b));
    let errs = OpenApi::new("api", "1.0.0")
        .try_merge_router(&wildcard_collision)
        .unwrap_err();
    assert_eq!(
        errs[0].issue,
        RouterIssue::PathCollision {
            existing_path: "/files/{a}".to_owned(),
            conflicting_path: "/files/{b}".to_owned(),
            method: "GET".to_owned(),
            same_method: true,
        }
    );

    // 3. Same method, Salvo-equivalent trailing slash (`GET /users` vs `GET /users/`).
    let slash_collision = Router::new()
        .push(Router::with_path("/users").get(noop_endpoint))
        .push(Router::with_path("/users/").get(noop_endpoint));
    let errs = OpenApi::new("api", "1.0.0")
        .try_merge_router(&slash_collision)
        .unwrap_err();
    assert_eq!(
        errs[0].issue,
        RouterIssue::PathCollision {
            existing_path: "/users".to_owned(),
            conflicting_path: "/users/".to_owned(),
            method: "GET".to_owned(),
            same_method: true,
        }
    );

    // 4. Different methods, conflicting OAS template hierarchy (`GET /pets/{id}` vs `POST
    //    /pets/{name}`).
    let hierarchy_collision = Router::new()
        .push(Router::with_path("pets/{id}").get(by_id))
        .push(Router::with_path("pets/{name}").post(by_name));
    let errs = OpenApi::new("api", "1.0.0")
        .try_merge_router(&hierarchy_collision)
        .unwrap_err();
    assert_eq!(
        errs[0].issue,
        RouterIssue::PathCollision {
            existing_path: "/pets/{id}".to_owned(),
            conflicting_path: "/pets/{name}".to_owned(),
            method: "POST".to_owned(),
            same_method: false,
        }
    );

    // 5. Different methods with matching parameter name (`GET /pets/{id:num}` + `POST /pets/{id}`)
    //    share one PathItem cleanly in strict mode!
    let compatible = Router::new()
        .push(Router::with_path("pets/{id:num}").get(by_id))
        .push(Router::with_path("pets/{id}").post(by_id));
    let doc = OpenApi::new("api", "1.0.0")
        .try_merge_router(&compatible)
        .expect("matching template variable across methods must merge cleanly");
    assert_eq!(doc.paths.len(), 1);
    assert!(
        doc.paths["/pets/{id}"]
            .operations
            .contains_key(&PathItemType::Get)
    );
    assert!(
        doc.paths["/pets/{id}"]
            .operations
            .contains_key(&PathItemType::Post)
    );
    let _ = Operation::new();
}
