//! Domain types and imported Jiff types can have identical short names.
#![allow(dead_code)]

use salvo_oapi::{Components, ToSchema};
use serde_json::json;

#[derive(ToSchema)]
struct Span {
    length: u32,
}

#[derive(ToSchema)]
struct Record {
    sample: Span,
    samples: Vec<Span>,
}

#[test]
fn local_span_keeps_its_object_schema() {
    let mut components = Components::new();
    let _ = Record::to_schema(&mut components);
    let schemas = &json!(components)["schemas"];
    let schema = |name: &str| {
        schemas
            .as_object()
            .unwrap()
            .iter()
            .find(|(key, _)| key.ends_with(name))
            .unwrap()
            .1
    };
    let properties = &schema("Record")["properties"];
    let span = &properties["sample"];
    assert!(span["$ref"].as_str().unwrap().ends_with("Span"));
    assert_eq!(properties["samples"]["items"], *span);
    assert_eq!(schema("Span")["properties"]["length"]["type"], "integer");
}

#[cfg(feature = "jiff")]
#[test]
fn imported_and_qualified_spans_agree() {
    use jiff::Span;

    #[derive(ToSchema)]
    struct Intervals {
        imported: Span,
        qualified: jiff::Span,
        nested: Vec<Span>,
    }

    let mut components = Components::new();
    let _ = Intervals::to_schema(&mut components);
    let schemas = json!(components);
    let properties = &schemas["schemas"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()["properties"];
    let expected = json!({"type": "string", "format": "duration"});
    assert_eq!(properties["imported"], expected);
    assert_eq!(properties["qualified"], expected);
    assert_eq!(properties["nested"]["items"], expected);
}
