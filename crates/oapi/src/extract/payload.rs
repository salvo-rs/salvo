//! Request body extractors for the API operation.

pub use salvo_core::extract::{FormBody, JsonBody};
#[cfg(feature = "multipart")]
#[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
pub use salvo_core::extract::{FormFile, FormFiles};
use serde::Deserialize;

use crate::endpoint::EndpointArgRegister;
#[cfg(feature = "multipart")]
use crate::schema::AllOf;
use crate::schema::AnyOf;
#[cfg(feature = "multipart")]
use crate::{Array, BasicType, KnownFormat, SchemaFormat};
use crate::{
    Components, Content, Object, Operation, RefOr, RequestBody, Required, Schema, ToRequestBody,
    ToSchema,
};

// Resolve only the outer schema: nested references (including recursive types)
// remain intact. A bounded traversal also handles cyclic reference aliases.
pub(crate) fn resolve_form_schema(components: &Components, schema: RefOr<Schema>) -> RefOr<Schema> {
    let mut resolved = schema.clone();
    for _ in 0..=components.schemas.len() {
        let RefOr::Ref(reference) = &resolved else {
            return resolved;
        };
        if !reference.description.is_empty() || !reference.summary.is_empty() {
            return schema;
        }
        let Some(name) = reference.ref_location.strip_prefix("#/components/schemas/") else {
            return schema;
        };
        let name = name.replace("~1", "/").replace("~0", "~");
        let Some(next) = components.schemas.get(&name) else {
            return schema;
        };
        resolved = next.clone();
    }
    schema
}

#[cfg(feature = "multipart")]
fn is_field_group(object: &Object) -> bool {
    let mut shape = object.clone();
    shape.properties.clear();
    shape.required.clear();
    shape == Object::new()
}

#[cfg(feature = "multipart")]
fn merge_form_schemas(
    components: &Components,
    left: RefOr<Schema>,
    right: RefOr<Schema>,
) -> RefOr<Schema> {
    let left = resolve_form_schema(components, left);
    let right = resolve_form_schema(components, right);
    if let (RefOr::Type(Schema::Object(left)), RefOr::Type(Schema::Object(right))) = (&left, &right)
        && (is_field_group(left) || is_field_group(right))
    {
        // Add file fields to the form object itself. Using allOf with a closed
        // form object (additionalProperties: false) would reject every file.
        let (mut object, fields) = if is_field_group(right) {
            (left.clone(), right)
        } else {
            (right.clone(), left)
        };
        for (name, schema) in &fields.properties {
            let schema = match object.properties.get(name).cloned() {
                Some(existing) if existing != *schema => {
                    AllOf::new().item(existing).item(schema.clone()).into()
                }
                _ => schema.clone(),
            };
            object.properties.insert(name.clone(), schema);
        }
        object.required.extend(fields.required.iter().cloned());
        return RefOr::Type(Schema::Object(object));
    }
    // Preserve constraints and unresolved/external references for schemas that
    // cannot be flattened without changing their meaning.
    AllOf::new().item(left).item(right).into()
}

#[cfg(feature = "multipart")]
pub(crate) fn register_form_schema<'a>(
    components: &Components,
    operation: &'a mut Operation,
    schema: impl Into<RefOr<Schema>>,
) -> Option<&'a mut RequestBody> {
    let body = operation
        .request_body
        .get_or_insert_with(|| RequestBody::new().into());
    let RefOr::Type(request_body) = body else {
        return None;
    };
    let content = request_body
        .contents
        .entry("multipart/form-data".into())
        .or_default();
    let schema = schema.into();
    content.schema = Some(match content.schema.take() {
        Some(existing) => merge_form_schemas(components, existing, schema),
        None => schema,
    });
    Some(request_body)
}

#[cfg(feature = "multipart")]
#[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
impl EndpointArgRegister for FormFile {
    fn register(components: &mut Components, operation: &mut Operation, arg: &str) {
        let schema = Schema::from(
            Object::new()
                .property(
                    arg,
                    Object::with_type(BasicType::String)
                        .format(SchemaFormat::KnownFormat(KnownFormat::Binary)),
                )
                .required(arg),
        );
        let Some(body) = register_form_schema(components, operation, schema) else {
            return;
        };
        body.required = Some(Required::True);
        body.description
            .get_or_insert_with(|| "Upload a file.".into());
    }

    fn register_optional(components: &mut Components, operation: &mut Operation, arg: &str) {
        let schema = Schema::from(
            Object::new().property(
                arg,
                Object::with_type(BasicType::String)
                    .format(SchemaFormat::KnownFormat(KnownFormat::Binary)),
            ),
        );
        let Some(body) = register_form_schema(components, operation, schema) else {
            return;
        };
        body.required.get_or_insert(Required::False);
        body.description
            .get_or_insert_with(|| "Upload a file.".into());
    }
}

#[cfg(feature = "multipart")]
#[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
impl EndpointArgRegister for FormFiles {
    fn register(components: &mut Components, operation: &mut Operation, arg: &str) {
        let schema = Schema::from(
            Object::new()
                .property(
                    arg,
                    Array::new().items(Schema::from(
                        Object::with_type(BasicType::String)
                            .format(SchemaFormat::KnownFormat(KnownFormat::Binary)),
                    )),
                )
                .required(arg),
        );
        let Some(body) = register_form_schema(components, operation, schema) else {
            return;
        };
        body.required = Some(Required::True);
        body.description
            .get_or_insert_with(|| "Upload files.".into());
    }

    fn register_optional(components: &mut Components, operation: &mut Operation, arg: &str) {
        let schema = Schema::from(
            Object::new().property(
                arg,
                Array::new().items(Schema::from(
                    Object::with_type(BasicType::String)
                        .format(SchemaFormat::KnownFormat(KnownFormat::Binary)),
                )),
            ),
        );
        let Some(body) = register_form_schema(components, operation, schema) else {
            return;
        };
        body.required.get_or_insert(Required::False);
        body.description
            .get_or_insert_with(|| "Upload files.".into());
    }
}

fn register_form_body(
    components: &Components,
    operation: &mut Operation,
    schema: RefOr<Schema>,
    required: Required,
) {
    #[cfg(feature = "multipart")]
    let Some(body) = register_form_schema(components, operation, schema.clone()) else {
        return;
    };
    #[cfg(not(feature = "multipart"))]
    let Some(body) = ({
        let _ = components;
        match operation
            .request_body
            .get_or_insert_with(|| RequestBody::new().into())
        {
            RefOr::Type(request_body) => Some(request_body),
            RefOr::Ref(_) => None,
        }
    }) else {
        return;
    };
    if required == Required::True {
        body.required = Some(Required::True);
    } else {
        body.required.get_or_insert(required);
    }
    body.description = Some("Extract form format data from request.".into());
    super::metadata::upsert_request_body_media_content(
        components,
        body,
        "application/x-www-form-urlencoded",
        schema,
    );
}

impl<'de, T> ToRequestBody for FormBody<T>
where
    T: Deserialize<'de> + ToSchema,
{
    fn to_request_body(components: &mut Components) -> RequestBody {
        let schema = T::to_schema(components);
        let body = RequestBody::new()
            .required(Required::True)
            .description("Extract form format data from request.")
            .add_content(
                "application/x-www-form-urlencoded",
                Content::new(schema.clone()),
            );
        #[cfg(feature = "multipart")]
        let body = body.add_content("multipart/form-data", Content::new(schema));
        body
    }
}

impl<'de, T> EndpointArgRegister for FormBody<T>
where
    T: Deserialize<'de> + ToSchema,
{
    fn register(components: &mut Components, operation: &mut Operation, _arg: &str) {
        let schema = T::to_schema(components);
        register_form_body(components, operation, schema, Required::True);
    }

    fn register_optional(components: &mut Components, operation: &mut Operation, _arg: &str) {
        let schema = T::to_schema(components);
        let optional_schema = optional_form_schema(components, schema);
        register_form_body(components, operation, optional_schema, Required::False);
    }
}

impl<'de, T> ToRequestBody for JsonBody<T>
where
    T: Deserialize<'de> + ToSchema,
{
    fn to_request_body(components: &mut Components) -> RequestBody {
        RequestBody::new()
            .required(Required::True)
            .description("Extract json format data from request.")
            .add_content("application/json", Content::new(T::to_schema(components)))
    }
}

impl<'de, T> EndpointArgRegister for JsonBody<T>
where
    T: Deserialize<'de> + ToSchema,
{
    fn register(components: &mut Components, operation: &mut Operation, _arg: &str) {
        if matches!(operation.request_body, Some(RefOr::Ref(_))) {
            return;
        }
        if let Some(RefOr::Type(existing)) = operation.request_body.as_mut() {
            let schema = T::to_schema(components);
            existing.required = Some(Required::True);
            existing
                .description
                .get_or_insert_with(|| "Extract json format data from request.".into());
            super::metadata::upsert_request_body_media_content(
                components,
                existing,
                "application/json",
                schema,
            );
        } else {
            operation.request_body = Some(Self::to_request_body(components).into());
        }
    }

    fn register_optional(components: &mut Components, operation: &mut Operation, _arg: &str) {
        if matches!(operation.request_body, Some(RefOr::Ref(_))) {
            return;
        }
        if let Some(RefOr::Type(existing)) = operation.request_body.as_mut() {
            let raw_schema = T::to_schema(components);
            let schema = optional_form_schema(components, raw_schema);
            existing.required.get_or_insert(Required::False);
            existing
                .description
                .get_or_insert_with(|| "Extract json format data from request.".into());
            super::metadata::upsert_request_body_media_content(
                components,
                existing,
                "application/json",
                schema,
            );
        } else {
            let request_body = Self::to_request_body(components).required(Required::False);
            operation.request_body = Some(request_body.into());
        }
    }
}

fn optional_form_schema(components: &Components, schema: RefOr<Schema>) -> RefOr<Schema> {
    match resolve_form_schema(components, schema.clone()) {
        RefOr::Type(Schema::Object(mut object)) => {
            object.required.clear();
            RefOr::Type(Schema::Object(object))
        }
        _ => AnyOf::new().item(schema).item(Object::new()).into(),
    }
}

#[cfg(test)]
mod tests {
    use assert_json_diff::assert_json_eq;
    use serde_json::json;

    use super::*;

    #[cfg(feature = "multipart")]
    #[test]
    fn multipart_file_fields_accumulate_and_remain_required() {
        let mut components = Components::new();
        let mut operation = Operation::new();
        FormFile::register(&mut components, &mut operation, "front");
        FormFile::register(&mut components, &mut operation, "back");
        FormFiles::register(&mut components, &mut operation, "attachments");
        let body = serde_json::to_value(operation.request_body.unwrap()).unwrap();
        let schema = &body["content"]["multipart/form-data"]["schema"];
        assert_eq!(schema["properties"]["front"]["format"], "binary");
        assert_eq!(schema["properties"]["back"]["format"], "binary");
        assert_eq!(
            schema["properties"]["attachments"]["items"]["format"],
            "binary"
        );
        assert_eq!(schema["required"], json!(["front", "back", "attachments"]));
        assert_eq!(body["required"], true);
    }

    #[cfg(feature = "multipart")]
    #[test]
    fn multipart_form_and_files_merge_in_either_parameter_order() {
        #[derive(Deserialize)]
        struct Fields;
        impl ToSchema for Fields {
            fn to_schema(components: &mut Components) -> RefOr<Schema> {
                components.schemas.insert(
                    "Fields",
                    Object::new()
                        .description("Text fields")
                        .property("title", Object::with_type(BasicType::String))
                        .required("title")
                        .additional_properties(crate::schema::AdditionalProperties::FreeForm(
                            false,
                        )),
                );
                crate::Ref::from_schema_name("Fields").into()
            }
        }

        for files_first in [false, true] {
            let mut components = Components::new();
            let mut operation = Operation::new();
            if files_first {
                FormFile::register(&mut components, &mut operation, "cover");
            }
            FormBody::<Fields>::register(&mut components, &mut operation, "fields");
            if !files_first {
                FormFile::register(&mut components, &mut operation, "cover");
            }
            FormFiles::register(&mut components, &mut operation, "attachments");
            let body = serde_json::to_value(operation.request_body.unwrap()).unwrap();
            let schema = &body["content"]["multipart/form-data"]["schema"];
            assert_eq!(schema["properties"]["title"]["type"], "string");
            assert_eq!(schema["properties"]["cover"]["format"], "binary");
            assert_eq!(schema["properties"]["attachments"]["type"], "array");
            assert_eq!(schema["additionalProperties"], false);
            assert_eq!(schema["description"], "Text fields");
            let required = schema["required"].as_array().unwrap();
            for name in ["title", "cover", "attachments"] {
                assert!(
                    required.contains(&json!(name)),
                    "{name}, files_first={files_first}"
                );
            }
            assert_eq!(body["required"], true);
            assert_eq!(
                body["content"]["application/x-www-form-urlencoded"]["schema"]["$ref"],
                "#/components/schemas/Fields"
            );
            // Adding files must not change the reusable text-only schema.
            let original = serde_json::to_value(&components.schemas["Fields"]).unwrap();
            assert!(original["properties"].get("cover").is_none());
        }
    }

    #[cfg(feature = "multipart")]
    #[test]
    fn multipart_schema_preserves_external_and_cyclic_references() {
        let mut components = Components::new();
        components
            .schemas
            .insert("Cycle", crate::Ref::from_schema_name("Cycle"));
        for reference in [
            "https://example.com/schema.json",
            "#/components/schemas/Cycle",
        ] {
            let mut operation = Operation::new();
            operation.request_body = Some(
                RequestBody::new()
                    .add_content(
                        "multipart/form-data",
                        Content::new(crate::Ref::new(reference)),
                    )
                    .into(),
            );
            FormFile::register(&mut components, &mut operation, "file");
            let value = serde_json::to_value(operation.request_body.unwrap()).unwrap();
            let all_of = &value["content"]["multipart/form-data"]["schema"]["allOf"];
            assert_eq!(all_of[0]["$ref"], reference);
            assert_eq!(all_of[1]["properties"]["file"]["format"], "binary");
        }
    }

    #[test]
    fn test_form_body_to_request_body() {
        let mut components = Components::default();
        let request_body = FormBody::<String>::to_request_body(&mut components);
        #[cfg(feature = "multipart")]
        let expected = json!({
            "required": true,
            "description": "Extract form format data from request.",
            "content": {
                "application/x-www-form-urlencoded": {
                    "schema": { "type": "string" }
                },
                "multipart/form-data": {
                    "schema": { "type": "string" }
                }
            }
        });
        #[cfg(not(feature = "multipart"))]
        let expected = json!({
            "required": true,
            "description": "Extract form format data from request.",
            "content": {
                "application/x-www-form-urlencoded": {
                    "schema": { "type": "string" }
                }
            }
        });
        assert_json_eq!(request_body, expected);
    }

    #[test]
    fn test_form_body_register() {
        let mut components = Components::new();
        let mut operation = Operation::new();
        FormBody::<String>::register(&mut components, &mut operation, "arg");

        #[cfg(feature = "multipart")]
        let expected = json!({
            "requestBody": {
                "content": {
                    "application/x-www-form-urlencoded": {
                        "schema": { "type": "string" }
                    },
                    "multipart/form-data": {
                        "schema": { "type": "string" }
                    }
                },
                "required": true,
                "description": "Extract form format data from request."
            },
            "responses": {}
        });
        #[cfg(not(feature = "multipart"))]
        let expected = json!({
            "requestBody": {
                "content": {
                    "application/x-www-form-urlencoded": {
                        "schema": { "type": "string" }
                    }
                },
                "required": true,
                "description": "Extract form format data from request."
            },
            "responses": {}
        });
        assert_json_eq!(operation, expected);
    }

    #[test]
    fn test_json_body_to_request_body() {
        let mut components = Components::default();
        let request_body = JsonBody::<String>::to_request_body(&mut components);
        assert_json_eq!(
            request_body,
            json!({
                "required": true,
                "description": "Extract json format data from request.",
                "content": {
                    "application/json": {
                        "schema": { "type": "string" }
                    }
                }
            })
        );
    }

    #[test]
    fn test_json_body_register() {
        let mut components = Components::new();
        let mut operation = Operation::new();
        JsonBody::<String>::register(&mut components, &mut operation, "arg");

        assert_json_eq!(
            operation,
            json!({
                "requestBody": {
                    "content": {
                        "application/json": {
                            "schema": { "type": "string" }
                        }
                    },
                    "required": true,
                "description": "Extract json format data from request."
                },
                "responses": {}
            })
        );
    }

    #[cfg(feature = "multipart")]
    #[test]
    fn optional_form_body_merged_with_required_file_keeps_form_fields_optional() {
        #[derive(Deserialize)]
        struct OptionalFields;
        impl ToSchema for OptionalFields {
            fn to_schema(components: &mut Components) -> RefOr<Schema> {
                components.schemas.insert(
                    "OptionalFields",
                    Object::new()
                        .property("title", Object::with_type(BasicType::String))
                        .required("title")
                        .additional_properties(crate::schema::AdditionalProperties::FreeForm(
                            false,
                        )),
                );
                crate::Ref::from_schema_name("OptionalFields").into()
            }
        }

        for file_first in [false, true] {
            let mut components = Components::new();
            let mut operation = Operation::new();
            if file_first {
                FormFile::register(&mut components, &mut operation, "cover");
            }
            Option::<FormBody<OptionalFields>>::register(&mut components, &mut operation, "fields");
            if !file_first {
                FormFile::register(&mut components, &mut operation, "cover");
            }

            let body = serde_json::to_value(operation.request_body.unwrap()).unwrap();
            assert_eq!(body["required"], true, "file_first={file_first}");
            let schema = &body["content"]["multipart/form-data"]["schema"];
            assert_eq!(schema["properties"]["title"]["type"], "string");
            assert_eq!(schema["properties"]["cover"]["format"], "binary");
            assert_eq!(schema["required"], json!(["cover"]));

            // Component schema itself must keep its original required fields intact.
            let stored = serde_json::to_value(&components.schemas["OptionalFields"]).unwrap();
            assert_eq!(stored["required"], json!(["title"]));
        }
    }
}
