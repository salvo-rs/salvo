use renamed_framework::prelude::*;
use serde::Deserialize;

#[derive(Debug, Deserialize, Extractible, renamed_api::ToSchema)]
#[salvo(extract(default_source(from = "query")))]
struct Query {
    value: String,
}

#[derive(renamed_api::ToSchema)]
struct Envelope<T> { value: T }

#[handler]
async fn plain() -> &'static str {
    "ok"
}

#[handler]
async fn generic_plain<T: Default + Scribe + Send + 'static>() -> T {
    T::default()
}

#[renamed_api::endpoint]
async fn described() -> &'static str {
    "ok"
}

#[renamed_api::endpoint]
async fn generic_described<T: Default + renamed_api::EndpointOutRegister + Scribe + Send + 'static>() -> T {
    T::default()
}

fn main() {
    let _ = <Query as renamed_framework::extract::Extractible>::metadata();
    let router = Router::with_path("contract")
        .get(described)
        .post(generic_described::<String>::new());
    let mut components = renamed_api::Components::new();
    let _ = <Envelope<String> as renamed_api::ToSchema>::to_schema(&mut components);
    let query_schema = <Query as renamed_api::ToSchema>::to_schema(&mut components);
    let doc = renamed_api::OpenApi::new("downstream contracts", "1")
        .components(components)
        .merge_router(&router);
    let mut value = serde_json::to_value(doc).unwrap();
    let parameter = renamed_api::Parameter::new("filter")
        .location(renamed_api::ParameterIn::Query)
        .content(
            "application/json",
            renamed_api::Content::new(query_schema.clone()),
        );
    value["paths"]["/contract"]["get"]["parameters"] = serde_json::json!([parameter]);
    let header = renamed_api::Header::with_content(
        "application/json",
        renamed_api::Content::new(renamed_api::Object::new()),
    );
    value["paths"]["/contract"]["get"]["responses"] = serde_json::json!({"200": {
        "description":"ok", "headers":{"x-contract":header}
    }});
    println!("{}", value);
    let _ = (plain, generic_plain::<&'static str>::new());
}
