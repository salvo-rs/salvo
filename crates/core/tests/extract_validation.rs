//! Integration tests for `Validate` and `Validated<E>` request extractors.

use salvo_core::catcher::Catcher;
use salvo_core::extract::{FormBody, JsonBody, Validate, Validated};
use salvo_core::http::ResBody;
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use serde::Deserialize;

#[allow(clippy::ptr_arg)]
fn disallow_reserved(name: &String) -> Result<(), &'static str> {
    if name.eq_ignore_ascii_case("root") {
        Err("reserved group name")
    } else {
        Ok(())
    }
}

#[derive(Debug, Deserialize, Validate)]
struct TagItem {
    #[salvo(schema(min_length = 2, max_length = 12))]
    label: String,
}

#[derive(Debug, Deserialize, Validate)]
struct GroupInput {
    #[salvo(schema(min_length = 2, max_length = 20))]
    #[cfg_attr(feature = "routing-regex", salvo(schema(pattern = "^[a-z0-9 ]+$")))]
    #[salvo(validate(custom = disallow_reserved))]
    new_name: Option<String>,
    #[salvo(schema(minimum = 1, maximum = 100, multiple_of = 5))]
    quota: u32,
    #[salvo(schema(min_items = 1, max_items = 3))]
    #[salvo(validate(nested))]
    tags: Vec<TagItem>,
}

#[derive(Debug, Deserialize, Extractible, Validate)]
#[salvo(extract(default_source(from = "query")))]
struct PageFilter {
    #[salvo(validate(minimum = 1, maximum = 50))]
    limit: u32,
}

#[derive(Debug, Deserialize)]
struct CustomRuleQuery {
    code: String,
}

impl Validate for CustomRuleQuery {
    type Error = &'static str;

    fn validate(&self) -> Result<(), Self::Error> {
        if self.code.starts_with("OK-") {
            Ok(())
        } else {
            Err("code must start with `OK-`")
        }
    }
}

#[handler]
async fn expose_validation_detail(res: &mut Response, ctrl: &mut FlowCtrl) {
    if let ResBody::Error(err) = &res.body
        && err.code == StatusCode::BAD_REQUEST
    {
        res.render(format!(
            "{}: {}",
            err.brief,
            err.detail.as_deref().unwrap_or_default()
        ));
        ctrl.skip_rest();
    }
}

#[handler]
async fn update_group(input: Validated<JsonBody<GroupInput>>) -> String {
    format!(
        "{}:{}:{}",
        input.new_name.as_deref().unwrap_or("-"),
        input.quota,
        input.tags[0].label
    )
}

#[handler]
async fn list_items(filter: Validated<PageFilter>) -> String {
    format!("limit={}", filter.limit)
}

#[handler]
async fn check_code(code: Validated<FormBody<CustomRuleQuery>>) -> String {
    code.code.clone()
}

#[tokio::test]
async fn derive_validate_enforces_schema_and_validate_rules() {
    let router = Router::new()
        .push(Router::with_path("groups").post(update_group))
        .push(Router::with_path("items").get(list_items))
        .push(Router::with_path("codes").post(check_code));
    let service = Service::new(router).catcher(Catcher::default().hoop(expose_validation_detail));

    // Valid payload passes.
    let mut ok = TestClient::post("http://localhost/groups")
        .add_header("content-type", "application/json", true)
        .body(r#"{"new_name":"dev team","quota":25,"tags":[{"label":"rust"}]}"#)
        .send(&service)
        .await;
    assert_eq!(ok.status_code, Some(StatusCode::OK));
    assert_eq!(ok.take_string().await.expect("text"), "dev team:25:rust");

    // Multiple violations (length, range/multiple_of, nested Vec item length) are all reported.
    let mut bad = TestClient::post("http://localhost/groups")
        .add_header("content-type", "application/json", true)
        .body(r#"{"new_name":"A","quota":103,"tags":[{"label":"x"}]}"#)
        .send(&service)
        .await;
    assert_eq!(bad.status_code, Some(StatusCode::BAD_REQUEST));
    let text = bad.take_string().await.expect("error text");
    assert!(text.contains("request validation failed"), "{text}");
    assert!(text.contains("field `new_name`"), "{text}");
    assert!(text.contains("field `quota`"), "{text}");
    assert!(text.contains("field `tags[0].label`"), "{text}");

    // Custom validator is enforced.
    let mut reserved = TestClient::post("http://localhost/groups")
        .add_header("content-type", "application/json", true)
        .body(r#"{"new_name":"root","quota":10,"tags":[{"label":"ops"}]}"#)
        .send(&service)
        .await;
    assert_eq!(reserved.status_code, Some(StatusCode::BAD_REQUEST));
    let text = reserved.take_string().await.expect("error text");
    assert!(text.contains("reserved group name"), "{text}");

    // Direct `#[derive(Extractible, Validate)]` struct works with `Validated<PageFilter>`.
    let mut bad_filter = TestClient::get("http://localhost/items?limit=99")
        .send(&service)
        .await;
    assert_eq!(bad_filter.status_code, Some(StatusCode::BAD_REQUEST));
    let text = bad_filter.take_string().await.expect("error text");
    assert!(text.contains("field `limit`"), "{text}");

    // Custom `impl Validate` works with `Validated<FormBody<T>>`.
    let mut bad_code = TestClient::post("http://localhost/codes")
        .raw_form("code=BAD-123")
        .send(&service)
        .await;
    assert_eq!(bad_code.status_code, Some(StatusCode::BAD_REQUEST));
    let text = bad_code.take_string().await.expect("error text");
    assert!(text.contains("code must start with `OK-`"), "{text}");
}

#[cfg(feature = "routing-regex")]
#[test]
fn patterns_reject_invalid_input_on_first_use_and_cache_hits() {
    #[derive(Validate)]
    struct Tag {
        #[salvo(validate(pattern = "^[a-z]{3}$", message = "invalid tag"))]
        name: Option<String>,
    }

    assert!(Tag { name: None }.validate().is_ok());
    for name in ["ABC", "123"] {
        let err = Tag {
            name: Some(name.to_owned()),
        }
        .validate()
        .expect_err("pattern mismatch");
        assert_eq!(err.fields()["name"], ["invalid tag"]);
    }
    assert!(
        Tag {
            name: Some("abc".to_owned())
        }
        .validate()
        .is_ok()
    );
}

#[test]
fn generic_schema_options_do_not_hide_constraints() {
    #[derive(Validate)]
    struct Input {
        #[salvo(schema(value_type = Vec<String>, min_items = 1))]
        tags: Vec<String>,
    }
    assert!(Input { tags: vec![] }.validate().is_err());
}

#[test]
fn decimal_multiples_respect_the_precision_of_both_operands() {
    #[derive(Validate)]
    struct Input {
        #[salvo(validate(multiple_of = 0.1))]
        single: f32,
        #[salvo(validate(multiple_of = 0.1_f32))]
        single_factor: f32,
        #[salvo(validate(multiple_of = 0.1))]
        double: f64,
    }

    for value in [0.3, -0.3, 0.9, 0.0] {
        Input {
            single: value,
            single_factor: value,
            double: 0.3,
        }
        .validate()
        .expect("decimal multiples should survive rounding");
    }
    for value in [0.31, 1e-12, 500_000.06, f32::INFINITY, f32::NAN] {
        let errors = Input {
            single: value,
            single_factor: value,
            double: 0.300000001,
        }
        .validate()
        .expect_err("reject nonmultiples at each precision");
        assert_eq!(errors.fields().len(), 3, "{errors}");
    }
}

#[test]
fn numeric_rules_keep_exact_integer_boundaries_and_reject_tiny_nonmultiples() {
    #[derive(Validate)]
    struct Input {
        #[salvo(schema(maximum = 9007199254740992))]
        max: u64,
        #[salvo(validate(exclusive_minimum = 9007199254740992))]
        above: u64,
        #[salvo(validate(minimum = -9007199254740992))]
        min: i64,
        #[salvo(schema(multiple_of = 10000000000))]
        count: u64,
        #[salvo(validate(multiple_of = 0.1))]
        ratio: f64,
    }
    let mut input = Input {
        max: 9_007_199_254_740_992,
        above: 9_007_199_254_740_993,
        min: -9_007_199_254_740_992,
        count: 10_000_000_000,
        ratio: 0.3,
    };
    input
        .validate()
        .expect("adjacent integers and decimal multiple");
    input.max += 1;
    input.above -= 1;
    input.min -= 1;
    input.count = 1;
    input.ratio = 1e-12;
    let errors = input.validate().expect_err("invalid bounds and multiples");
    for field in ["max", "above", "min", "count", "ratio"] {
        assert!(errors.fields().contains_key(field), "{errors}");
    }
}

#[test]
fn validates_optional_nested_data_and_collection_boundaries() {
    use std::collections::BTreeMap;

    #[derive(Validate)]
    struct Settings {
        #[salvo(validate(nested))]
        tag: Option<TagItem>,
        #[salvo(schema(min_properties = 1, max_properties = 2))]
        labels: BTreeMap<String, bool>,
        #[salvo(validate(min_items = 1, max_items = 2))]
        ids: Vec<u32>,
        #[salvo(validate(exclusive_minimum = 0, exclusive_maximum = 10))]
        weight: Option<f64>,
    }

    let mut settings = Settings {
        tag: None,
        labels: BTreeMap::from([("a".to_owned(), true)]),
        ids: vec![1, 2],
        weight: None,
    };
    settings.validate().expect("valid collection sizes");
    settings.tag = Some(TagItem {
        label: "猫".to_owned(),
    });
    settings.labels.clear();
    settings.ids.clear();
    settings.weight = Some(0.0);
    let errors = settings.validate().expect_err("lower bounds");
    for field in ["tag.label", "labels", "ids", "weight"] {
        assert!(errors.fields().contains_key(field), "{errors}");
    }

    settings.tag = Some(TagItem {
        label: "猫猫".to_owned(),
    });
    settings.labels = ["a", "b", "c"].map(|s| (s.to_owned(), true)).into();
    settings.ids = vec![1, 2, 3];
    settings.weight = Some(10.0);
    let errors = settings.validate().expect_err("upper bounds");
    assert!(!errors.fields().contains_key("tag.label"));
    for field in ["labels", "ids", "weight"] {
        assert!(errors.fields().contains_key(field), "{errors}");
    }
}

#[tokio::test]
async fn optional_extractor_still_rejects_a_present_invalid_value() {
    #[handler]
    async fn optional_filter(filter: Option<Validated<PageFilter>>) -> String {
        filter.map_or_else(|| "absent".to_owned(), |f| f.limit.to_string())
    }

    let service = Service::new(Router::new().get(optional_filter));
    for (query, expected) in [("", "absent"), ("?limit=5", "5")] {
        let mut res = TestClient::get(format!("http://localhost/{query}"))
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        assert_eq!(res.take_string().await.expect("filter result"), expected);
    }
    let res = TestClient::get("http://localhost/?limit=0")
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
}
