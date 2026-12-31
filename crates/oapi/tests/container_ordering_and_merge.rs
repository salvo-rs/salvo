#![allow(clippy::unwrap_used)]
//! Tests for fixed `PathMap` / `PropMap` containers, explicit `OutputOrder`,
//! `Object::remove_property`, `OpenApi::merge`, and recursive `$ref` rewriting.

use std::any::TypeId;
use std::collections::BTreeMap;

use indexmap::IndexMap;
use salvo_core::http::ResBody;
use salvo_core::test::TestClient;
use salvo_core::{Depot, FlowCtrl, Handler};
use salvo_oapi::schema::{AllOf, AnyOf, Array, BasicType, Discriminator, OneOf};
use salvo_oapi::security::{AuthorizationCode, Flow, OAuth2, Password, Scopes, SecurityScheme};
use salvo_oapi::{
    Components, Content, MapOrder, Object, OpenApi, Operation, OutputOrder, Parameter, ParameterIn,
    PathItem, PathItemType, PathMap, Paths, PropMap, Ref, RefOr, RequestBody, Response, Schema,
};
use serde_json::json;

#[test]
fn path_map_and_prop_map_expose_complete_order_preserving_api() {
    let mut map = PropMap::with_capacity(8);
    assert!(map.is_empty());
    assert_eq!(map.len(), 0);

    assert_eq!(map.insert("z".to_owned(), 1), None);
    assert_eq!(map.insert("a".to_owned(), 2), None);
    assert_eq!(map.insert("m".to_owned(), 3), None);
    assert_eq!(map.insert("b".to_owned(), 4), None);
    // Overwriting an existing key keeps its slot.
    assert_eq!(map.insert("a".to_owned(), 20), Some(2));
    assert_eq!(
        map.keys().map(String::as_str).collect::<Vec<_>>(),
        ["z", "a", "m", "b"]
    );
    assert_eq!(map.values().copied().collect::<Vec<_>>(), [1, 20, 3, 4]);

    // Order-preserving remove (via shift_remove).
    assert_eq!(map.remove("a"), Some(20));
    assert_eq!(
        map.keys().map(String::as_str).collect::<Vec<_>>(),
        ["z", "m", "b"]
    );
    assert_eq!(map.remove_entry("m"), Some(("m".to_owned(), 3)));
    assert_eq!(
        map.keys().map(String::as_str).collect::<Vec<_>>(),
        ["z", "b"]
    );

    // Entry, get, get_mut, get_key_value, contains_key, Index/IndexMut.
    map.entry("k".to_owned()).or_insert(99);
    assert!(map.contains_key("k"));
    assert_eq!(map.get("k"), Some(&99));
    assert_eq!(map.get_key_value("k"), Some((&"k".to_owned(), &99)));
    *map.get_mut("k").unwrap() = 100;
    assert_eq!(map["k"], 100);
    map["k"] = 101;
    assert_eq!(map["k"], 101);

    // Append keeps existing slots on overwrite and appends new entries in `other`'s order.
    let mut other = PropMap::from([
        ("z".to_owned(), 10),
        ("c".to_owned(), 5),
        ("a".to_owned(), 6),
    ]);
    map.append(&mut other);
    assert!(other.is_empty());
    assert_eq!(
        map.iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect::<Vec<_>>(),
        [("z", 10), ("b", 4), ("k", 101), ("c", 5), ("a", 6)]
    );

    // Retain and values_mut / iter_mut.
    for v in map.values_mut() {
        *v += 1;
    }
    map.retain(|k, _| k != "k");
    assert_eq!(
        map.iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect::<Vec<_>>(),
        [("z", 11), ("b", 5), ("c", 6), ("a", 7)]
    );

    // Conversions and sort_keys.
    let btree = BTreeMap::from([("x".to_owned(), 1), ("w".to_owned(), 2)]);
    let mut path_map = PathMap::from(btree);
    let idx: IndexMap<String, i32> = IndexMap::from([("p2".to_owned(), 2), ("p1".to_owned(), 1)]);
    path_map.extend(PathMap::from(idx));
    assert_eq!(
        path_map.keys().map(String::as_str).collect::<Vec<_>>(),
        ["w", "x", "p2", "p1"]
    );
    path_map.sort_keys();
    assert_eq!(
        path_map.keys().map(String::as_str).collect::<Vec<_>>(),
        ["p1", "p2", "w", "x"]
    );
    let back_to_index: IndexMap<String, i32> = path_map.clone().into();
    assert_eq!(back_to_index.len(), 4);
    path_map.clear();
    assert!(path_map.is_empty());
}

fn build_ordered_fixture() -> OpenApi {
    let user_obj = Object::new()
        .property("z_field", Object::with_type(BasicType::String))
        .required("z_field")
        .property("a_field", Object::with_type(BasicType::Integer))
        .required("a_field")
        .property("m_field", Object::with_type(BasicType::Boolean))
        .add_extension("x-z-obj", json!(1))
        .add_extension("x-a-obj", json!(2));

    let paths = Paths::new()
        .path(
            "/zeta",
            PathItem::new(
                PathItemType::Post,
                Operation::new()
                    .add_response("201", Response::new("Created"))
                    .add_response("200", Response::new("Ok"))
                    .add_response("400", Response::new("Bad")),
            )
            .add_operation(
                PathItemType::Get,
                Operation::new().add_response("200", Response::new("Get zeta")),
            )
            .extensions(PropMap::from([
                ("x-z-path".to_owned(), json!(true)),
                ("x-a-path".to_owned(), json!(false)),
            ])),
        )
        .path(
            "/alpha",
            PathItem::new(
                PathItemType::Get,
                Operation::new().add_response("200", Response::new("Get alpha")),
            ),
        );

    let oauth = SecurityScheme::OAuth2(OAuth2::new([
        Flow::Password(Password::new(
            "https://example.com/token",
            Scopes::from_iter([("z:write", "write z"), ("a:read", "read a")]),
        )),
        Flow::AuthorizationCode(AuthorizationCode::new(
            "https://example.com/auth",
            "https://example.com/token",
            Scopes::from_iter([("m:admin", "admin"), ("b:user", "user")]),
        )),
    ]));

    OpenApi::new("ordered api", "1.0.0")
        .paths(paths)
        .add_webhook(
            "z_hook",
            PathItem::new(
                PathItemType::Post,
                Operation::new().add_response("200", Response::new("z webhook")),
            ),
        )
        .add_webhook(
            "a_hook",
            PathItem::new(
                PathItemType::Post,
                Operation::new().add_response("200", Response::new("a webhook")),
            ),
        )
        .components(
            Components::new()
                .add_schema("ZetaModel", user_obj)
                .add_schema("AlphaModel", Object::with_type(BasicType::String))
                .add_security_scheme("z_auth", oauth)
                .add_security_scheme("a_auth", Ref::new("#/components/securitySchemes/z_auth")),
        )
        .add_extension("x-z-root", json!({"z_nested": 1, "a_nested": 2}))
        .add_extension("x-a-root", json!(true))
}

#[tokio::test]
async fn explicit_output_order_controls_json_yaml_deserialize_and_handler_deterministically() {
    let doc = build_ordered_fixture();
    assert_eq!(doc.get_output_order(), OutputOrder::sorted());

    let sorted_json = doc.to_json().unwrap();
    let preserve_json = doc.to_json_with(OutputOrder::preserve()).unwrap();
    assert_ne!(sorted_json, preserve_json);

    // Inspect exact key order by deserializing into order-preserving OpenApi!
    let parsed_sorted: OpenApi = serde_json::from_str(&sorted_json).unwrap();
    assert_eq!(
        parsed_sorted
            .paths
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["/alpha", "/zeta"]
    );
    assert_eq!(
        parsed_sorted
            .webhooks
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["a_hook", "z_hook"]
    );
    assert_eq!(
        parsed_sorted
            .components
            .schemas
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["AlphaModel", "ZetaModel"]
    );
    if let RefOr::Type(Schema::Object(obj)) = &parsed_sorted.components.schemas["ZetaModel"] {
        assert_eq!(
            obj.properties
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a_field", "m_field", "z_field"]
        );
        assert_eq!(
            obj.extensions
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["x-a-obj", "x-z-obj"]
        );
    } else {
        panic!("expected ZetaModel object");
    }
    // Nested `serde_json::Value::Object` keys inside `x-z-root` must also be sorted in `Sorted`
    // mode regardless of whether `serde_json/preserve_order` is unified.
    assert!(
        sorted_json.contains(r#""x-z-root":{"a_nested":2,"z_nested":1}"#),
        "nested json object must be sorted in Sorted mode: {sorted_json}"
    );

    // Now deserialize the `Preserve` JSON and verify exact insertion order survived round-trip
    // through `Paths::deserialize`, `PathItem::deserialize`, `Object`, and `deserialize_flows`!
    let parsed_preserve: OpenApi = serde_json::from_str(&preserve_json).unwrap();
    assert_eq!(
        parsed_preserve
            .paths
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["/zeta", "/alpha"]
    );
    assert_eq!(
        parsed_preserve
            .webhooks
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["z_hook", "a_hook"]
    );
    assert_eq!(
        parsed_preserve
            .components
            .schemas
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["ZetaModel", "AlphaModel"]
    );
    assert_eq!(
        parsed_preserve
            .extensions
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["x-z-root", "x-a-root"]
    );
    let zeta_path = &parsed_preserve.paths["/zeta"];
    assert_eq!(
        zeta_path.operations.keys().copied().collect::<Vec<_>>(),
        [PathItemType::Post, PathItemType::Get]
    );
    assert_eq!(
        zeta_path.operations[&PathItemType::Post]
            .responses
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["201", "200", "400"]
    );
    assert_eq!(
        zeta_path
            .extensions
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["x-z-path", "x-a-path"]
    );
    if let RefOr::Type(Schema::Object(obj)) = &parsed_preserve.components.schemas["ZetaModel"] {
        assert_eq!(
            obj.properties
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["z_field", "a_field", "m_field"]
        );
        assert_eq!(
            obj.extensions
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["x-z-obj", "x-a-obj"]
        );
    } else {
        panic!("expected ZetaModel object");
    }
    if let RefOr::Type(SecurityScheme::OAuth2(oauth)) =
        &parsed_preserve.components.security_schemes["z_auth"]
    {
        assert_eq!(
            oauth.flows.keys().map(String::as_str).collect::<Vec<_>>(),
            ["password", "authorizationCode"]
        );
    } else {
        panic!("expected OAuth2 security scheme");
    }

    // Re-serializing configured with `OutputOrder::preserve()` via `serde_json::to_string` AND
    // `OpenApiHandler` must match `preserve_json` byte-for-byte.
    let configured_preserve = doc.clone().output_order(OutputOrder::preserve());
    assert_eq!(
        serde_json::to_string(&configured_preserve).unwrap(),
        preserve_json
    );
    assert_eq!(
        configured_preserve.to_pretty_json().unwrap(),
        doc.to_pretty_json_with(OutputOrder::preserve()).unwrap()
    );

    // Independent path_order vs prop_order mixing works cleanly.
    let mixed = doc
        .clone()
        .path_order(MapOrder::Preserve)
        .prop_order(MapOrder::Sorted);
    let parsed_mixed: OpenApi = serde_json::from_str(&mixed.to_json().unwrap()).unwrap();
    assert_eq!(
        parsed_mixed
            .paths
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["/zeta", "/alpha"]
    );
    assert_eq!(
        parsed_mixed
            .components
            .schemas
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["AlphaModel", "ZetaModel"]
    );

    // Verify `OpenApiHandler` honors the document's configured `OutputOrder`.
    let handler = configured_preserve.into_handler();
    let mut req = TestClient::get("http://localhost/openapi.json").build();
    let mut res = salvo_core::Response::new();
    handler
        .handle(
            &mut req,
            &mut Depot::new(),
            &mut res,
            &mut FlowCtrl::default(),
        )
        .await;
    let ResBody::Once(bytes) = res.take_body() else {
        panic!("expected once body");
    };
    assert_eq!(std::str::from_utf8(&bytes).unwrap(), preserve_json);

    #[cfg(feature = "yaml")]
    {
        let yaml_preserve = doc.to_yaml_with(OutputOrder::preserve()).unwrap();
        let yaml_sorted = doc.to_yaml_with(OutputOrder::sorted()).unwrap();
        assert_ne!(yaml_preserve, yaml_sorted);
        let from_yaml: OpenApi = serde_norway::from_str(&yaml_preserve).unwrap();
        assert_eq!(
            from_yaml
                .paths
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["/zeta", "/alpha"]
        );
        assert_eq!(
            from_yaml
                .webhooks
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["z_hook", "a_hook"]
        );
    }

    // Golden byte-for-byte assertions across all Cargo feature combinations
    // (`--no-default-features`, `--all-features`, and `preserve-order` +
    // `serde_json/preserve_order`).
    let mini = OpenApi::new("feature-invariant", "1.0.0")
        .add_path(
            "/z",
            PathItem::new(
                PathItemType::Get,
                Operation::new()
                    .add_response("201", Response::new("created"))
                    .add_response("200", Response::new("ok")),
            ),
        )
        .add_path(
            "/a",
            PathItem::new(
                PathItemType::Get,
                Operation::new().add_response("200", Response::new("ok")),
            ),
        )
        .add_webhook(
            "w_z",
            PathItem::new(
                PathItemType::Post,
                Operation::new().add_response("200", Response::new("z")),
            ),
        )
        .add_webhook(
            "w_a",
            PathItem::new(
                PathItemType::Post,
                Operation::new().add_response("200", Response::new("a")),
            ),
        )
        .add_schema(
            "ZSchema",
            Object::new()
                .property("z_prop", Object::with_type(BasicType::String))
                .property("a_prop", Object::with_type(BasicType::Integer)),
        )
        .add_schema("ASchema", Object::with_type(BasicType::Boolean))
        .add_extension("x-z", json!({"z_k": 1, "a_k": 2}))
        .add_extension("x-a", json!(true));

    assert_eq!(
        mini.to_json_with(OutputOrder::sorted()).unwrap(),
        r#"{"openapi":"3.1.0","info":{"title":"feature-invariant","version":"1.0.0"},"paths":{"/a":{"get":{"responses":{"200":{"description":"ok"}}}},"/z":{"get":{"responses":{"200":{"description":"ok"},"201":{"description":"created"}}}}},"webhooks":{"w_a":{"post":{"responses":{"200":{"description":"a"}}}},"w_z":{"post":{"responses":{"200":{"description":"z"}}}}},"components":{"schemas":{"ASchema":{"type":"boolean"},"ZSchema":{"type":"object","properties":{"a_prop":{"type":"integer"},"z_prop":{"type":"string"}}}}},"x-a":true,"x-z":{"a_k":2,"z_k":1}}"#
    );
    let mut mini_preserve = mini;
    mini_preserve.extensions.insert("x-z".to_owned(), json!(42));
    assert_eq!(
        mini_preserve.to_json_with(OutputOrder::preserve()).unwrap(),
        r#"{"openapi":"3.1.0","info":{"title":"feature-invariant","version":"1.0.0"},"paths":{"/z":{"get":{"responses":{"201":{"description":"created"},"200":{"description":"ok"}}}},"/a":{"get":{"responses":{"200":{"description":"ok"}}}}},"webhooks":{"w_z":{"post":{"responses":{"200":{"description":"z"}}}},"w_a":{"post":{"responses":{"200":{"description":"a"}}}}},"components":{"schemas":{"ZSchema":{"type":"object","properties":{"z_prop":{"type":"string"},"a_prop":{"type":"integer"}}},"ASchema":{"type":"boolean"}}},"x-z":42,"x-a":true}"#
    );
}

#[test]
fn object_remove_property_removes_property_and_required_preserving_order() {
    let mut obj = Object::new()
        .property("first", Object::with_type(BasicType::String))
        .required("first")
        .property("middle", Object::with_type(BasicType::Integer))
        .required("middle")
        .property("last", Object::with_type(BasicType::Boolean))
        .required("last");

    let removed = obj.remove_property("middle");
    assert!(removed.is_some());
    assert_eq!(obj.remove_property("nonexistent"), None);
    assert_eq!(
        obj.properties
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["first", "last"]
    );
    assert_eq!(
        obj.required.iter().map(String::as_str).collect::<Vec<_>>(),
        ["first", "last"]
    );
}

#[test]
fn merge_handles_chained_schema_renames_preserving_order_and_rewrites_all_ref_locations() {
    struct LeftTypeA;
    struct LeftTypeB;
    struct RightTypeC;

    // `api_left` owns `"Model"` -> LeftTypeA and `"Model2"` -> LeftTypeB.
    let left_components = Components::new()
        .add_schema(
            "Model",
            Object::with_type(BasicType::String).description("left A"),
        )
        .add_schema(
            "Model2",
            Object::with_type(BasicType::Integer).description("left B"),
        );
    let mut left = OpenApi::new("left", "1.0")
        .components(left_components)
        .add_extension("x-shared", json!("from-left"))
        .add_extension("x-left-only", json!(1));
    left.components
        .assign_name::<LeftTypeA>(salvo_oapi::naming::NameRule::Force("Model"));
    left.components
        .assign_name::<LeftTypeB>(salvo_oapi::naming::NameRule::Force("Model2"));

    // `api_right` has:
    // - `"FirstKeep"` (stays first among right's new schemas),
    // - `"Model"` owned by `LeftTypeB` -> maps to existing `"Model2"` (`A -> B`!),
    // - `"Model2"` owned by `RightTypeC` -> collides and renames to `"Model22"` (`B -> C` without
    //   clobbering!),
    // - `"LastKeep"` referencing `#/components/schemas/Model2` inside `Object.extensions`,
    //   `Ref.extensions`, `AllOf.extensions`, `AnyOf.extensions`, `OneOf` `Discriminator`,
    //   `Array.extensions`, `webhooks`, `paths`, and `OpenApi.extensions`!
    let mut sibling_ref = Ref::from_schema_name("Model2");
    sibling_ref.extensions.insert(
        "not".to_owned(),
        json!({ "$ref": "#/components/schemas/Model" }),
    );

    let complex_schema = Object::new()
        .property("direct", RefOr::Ref(sibling_ref))
        .property(
            "composed_all",
            AllOf::new()
                .item(Ref::from_schema_name("Model2"))
                .add_extension(
                    "unevaluatedProperties",
                    json!({ "$ref": "#/components/schemas/Model2" }),
                ),
        )
        .property(
            "composed_any",
            AnyOf::new()
                .item(Ref::from_schema_name("Model"))
                .add_extension("if", json!({ "$ref": "#/components/schemas/Model2" })),
        )
        .property(
            "composed_one",
            OneOf::new()
                .item(Ref::from_schema_name("Model2"))
                .discriminator(
                    Discriminator::new("kind")
                        .add_mapping("c", "#/components/schemas/Model2")
                        .default_mapping("Model2"),
                )
                .add_extension(
                    "dependentSchemas",
                    json!({ "extra": { "$ref": "#/components/schemas/Model2" } }),
                ),
        )
        .property(
            "arr",
            Array::new()
                .items(Ref::from_schema_name("Model2"))
                .add_extension("contains", json!({ "$ref": "#/components/schemas/Model2" })),
        )
        .add_extension(
            "additionalProperties",
            json!({ "$ref": "#/components/schemas/Model2" }),
        );

    let mut right = OpenApi::new("right", "1.0")
        .components(
            Components::new()
                .add_schema("FirstKeep", Object::with_type(BasicType::Boolean))
                .add_schema(
                    "Model",
                    Object::with_type(BasicType::Integer).description("dup of left B"),
                )
                .add_schema(
                    "Model2",
                    Object::with_type(BasicType::Number).description("right C"),
                )
                .add_schema("LastKeep", complex_schema)
                .add_parameter(
                    "SharedParam",
                    Parameter::new("filter")
                        .location(ParameterIn::Query)
                        .schema(Ref::from_schema_name("Model2")),
                ),
        )
        .add_path(
            "/right",
            PathItem::new(
                PathItemType::Post,
                Operation::new()
                    .request_body(RequestBody::new().add_content(
                        "application/json",
                        Content::new(Ref::from_schema_name("Model2")),
                    ))
                    .add_response(
                        "200",
                        Response::new("ok").add_content(
                            "application/json",
                            Content::new(Ref::from_schema_name("Model")),
                        ),
                    ),
            ),
        )
        .add_webhook(
            "onRightEvent",
            PathItem::new(
                PathItemType::Post,
                Operation::new().request_body(RequestBody::new().add_content(
                    "application/json",
                    Content::new(Ref::from_schema_name("Model2")),
                )),
            ),
        )
        .add_extension("x-shared", json!("from-right"))
        .add_extension(
            "x-right-schema",
            json!({ "$ref": "#/components/schemas/Model2" }),
        );
    // Bind right's NameRegistry owners so `"Model"` -> LeftTypeB (maps to `"Model2"`) and
    // `"Model2"` -> RightTypeC (maps to `"Model22"`).
    let _ = TypeId::of::<RightTypeC>();
    right
        .components
        .assign_name::<LeftTypeB>(salvo_oapi::naming::NameRule::Force("Model"));
    right
        .components
        .assign_name::<RightTypeC>(salvo_oapi::naming::NameRule::Force("Model2"));

    let merged = left.merge(right).output_order(OutputOrder::preserve());

    // 1. Extensions merged with keep-existing semantics and `$ref` rewritten.
    assert_eq!(merged.extensions["x-shared"], json!("from-left"));
    assert_eq!(merged.extensions["x-left-only"], json!(1));
    assert_eq!(
        merged.extensions["x-right-schema"],
        json!({ "$ref": "#/components/schemas/Model22" })
    );

    // 2. Chained rename preserved `RightTypeC`'s schema at `"Model22"` in its relative slot between
    //    `"FirstKeep"` and `"LastKeep"` without being clobbered by `"Model" -> "Model2"`.
    assert_eq!(
        merged
            .components
            .schemas
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["Model", "Model2", "FirstKeep", "Model22", "LastKeep"]
    );
    if let RefOr::Type(Schema::Object(right_c)) = &merged.components.schemas["Model22"] {
        assert_eq!(right_c.description.as_deref(), Some("right C"));
    } else {
        panic!("expected Model22 object");
    }

    // 3. Every `$ref` across paths, webhooks, Ref.extensions, Schema.*.extensions, and
    //    Discriminator was rewritten cleanly (`Model` -> `Model2`, `Model2` -> `Model22`).
    let value: serde_json::Value = serde_json::from_str(&merged.to_json().unwrap()).unwrap();
    let last_keep = &value["components"]["schemas"]["LastKeep"];
    assert_eq!(
        last_keep["properties"]["direct"]["$ref"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        last_keep["properties"]["direct"]["not"]["$ref"],
        "#/components/schemas/Model2"
    );
    assert_eq!(
        last_keep["properties"]["composed_all"]["unevaluatedProperties"]["$ref"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        last_keep["properties"]["composed_any"]["anyOf"][0]["$ref"],
        "#/components/schemas/Model2"
    );
    assert_eq!(
        last_keep["properties"]["composed_any"]["if"]["$ref"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        last_keep["properties"]["composed_one"]["discriminator"]["mapping"]["c"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        last_keep["properties"]["composed_one"]["discriminator"]["defaultMapping"],
        "Model22"
    );
    assert_eq!(
        last_keep["properties"]["composed_one"]["dependentSchemas"]["extra"]["$ref"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        last_keep["properties"]["arr"]["contains"]["$ref"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        last_keep["additionalProperties"]["$ref"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        value["paths"]["/right"]["post"]["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        value["paths"]["/right"]["post"]["responses"]["200"]["content"]["application/json"]["schema"]
            ["$ref"],
        "#/components/schemas/Model2"
    );
    assert_eq!(
        value["webhooks"]["onRightEvent"]["post"]["requestBody"]["content"]["application/json"]["schema"]
            ["$ref"],
        "#/components/schemas/Model22"
    );
    assert_eq!(
        value["components"]["parameters"]["SharedParam"]["schema"]["$ref"],
        "#/components/schemas/Model22"
    );
}
