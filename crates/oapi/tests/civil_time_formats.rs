//! Jiff civil values carry no UTC offset.
#![cfg(feature = "jiff")]

use salvo_oapi::{Components, ToSchema};
use serde_json::json;

#[test]
fn offset_free_values_use_plain_string_schemas() {
    let mut components = Components::new();
    let datetime: jiff::civil::DateTime = "2026-01-02T03:04:05".parse().unwrap();
    let time: jiff::civil::Time = "03:04:05".parse().unwrap();
    assert_eq!(json!(datetime), "2026-01-02T03:04:05");
    assert_eq!(json!(time), "03:04:05");
    for schema in [
        jiff::civil::Time::to_schema(&mut components),
        jiff::civil::DateTime::to_schema(&mut components),
    ] {
        assert_eq!(json!(schema), json!({"type": "string"}));
    }
    assert_eq!(
        json!(jiff::Timestamp::to_schema(&mut components))["format"],
        "date-time"
    );
    assert_eq!(
        json!(jiff::civil::Date::to_schema(&mut components))["format"],
        "date"
    );
}

#[test]
fn civil_fields_do_not_inherit_chrono_formats() {
    use jiff::civil::DateTime;
    #[allow(dead_code)]
    #[derive(ToSchema)]
    struct Appointment {
        starts: DateTime,
        ends: jiff::civil::Time,
    }
    let mut components = Components::new();
    let _ = Appointment::to_schema(&mut components);
    let schemas = json!(components);
    let fields = &schemas["schemas"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()["properties"];
    assert_eq!(fields["starts"], json!({"type": "string"}));
    assert_eq!(fields["ends"], json!({"type": "string"}));
}
