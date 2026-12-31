//! Implements [OpenAPI Components Object][components] holding reusable parts of an OpenAPI
//! document.
//!
//! [components]: https://spec.openapis.org/oas/latest.html#components-object
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    Callback, Content, Example, Header, Link, Parameter, PathItem, PropMap, RefOr, RequestBody,
    Response, Responses, Schema, Schemas, SecurityScheme,
};

/// Implements [OpenAPI Components Object][components] which holds supported
/// reusable objects.
///
/// Components can hold either reusable types themselves or references to other reusable
/// types.
///
/// [components]: https://spec.openapis.org/oas/latest.html#components-object
#[non_exhaustive]
#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Components {
    // Construction state is owned by this document and is not an OpenAPI field.
    #[serde(skip)]
    pub(crate) composition: crate::schema::CompositionState,

    #[serde(skip)]
    pub(crate) naming: crate::naming::NameRegistry,

    /// Map of reusable [OpenAPI Schema Object][schema]s.
    ///
    /// [schema]: https://spec.openapis.org/oas/latest.html#schema-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub schemas: Schemas,

    /// Map of reusable response name, to [OpenAPI Response Object][response]s or [OpenAPI
    /// Reference][reference]s to [OpenAPI Response Object][response]s.
    ///
    /// [response]: https://spec.openapis.org/oas/latest.html#response-object
    /// [reference]: https://spec.openapis.org/oas/latest.html#reference-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub responses: Responses,

    /// Map of reusable [OpenAPI Parameter Object][parameter]s, indexed by name.
    ///
    /// [parameter]: https://spec.openapis.org/oas/latest.html#parameter-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub parameters: PropMap<String, RefOr<Parameter>>,

    /// Map of reusable [OpenAPI Example Object][example]s, indexed by name.
    ///
    /// [example]: https://spec.openapis.org/oas/latest.html#example-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub examples: PropMap<String, RefOr<Example>>,

    /// Map of reusable [OpenAPI Request Body Object][request_body]s, indexed by name.
    ///
    /// [request_body]: https://spec.openapis.org/oas/latest.html#request-body-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub request_bodies: PropMap<String, RefOr<RequestBody>>,

    /// Map of reusable [OpenAPI Header Object][header]s, indexed by header name.
    ///
    /// [header]: https://spec.openapis.org/oas/latest.html#header-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub headers: PropMap<String, RefOr<Header>>,

    /// Map of reusable [OpenAPI Security Scheme Object][security_scheme]s or references.
    ///
    /// Direct map insertions of inline schemes must convert them with `.into()`.
    /// Match [`RefOr::Type`] to access an inline scheme and [`RefOr::Ref`] to access a reference.
    ///
    /// [security_scheme]: https://spec.openapis.org/oas/latest.html#security-scheme-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub security_schemes: PropMap<String, RefOr<SecurityScheme>>,

    /// Map of reusable [OpenAPI Link Object][link]s, indexed by name.
    ///
    /// [link]: https://spec.openapis.org/oas/latest.html#link-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub links: PropMap<String, RefOr<Link>>,

    /// Map of reusable [OpenAPI Callback Object][callback]s, indexed by name.
    ///
    /// [callback]: https://spec.openapis.org/oas/latest.html#callback-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub callbacks: PropMap<String, RefOr<Callback>>,

    /// Map of reusable [OpenAPI Path Item Object][path_item]s. Added in OpenAPI 3.1; entries
    /// here can be referenced from `paths` or `webhooks` via [`RefOr::Ref`].
    ///
    /// [path_item]: https://spec.openapis.org/oas/v3.1.0#path-item-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub path_items: PropMap<String, RefOr<PathItem>>,

    /// Map of reusable [OpenAPI Media Type Object][media_type]s, indexed by name. Added in
    /// OpenAPI 3.2; entries here can be referenced from any `content` map via [`RefOr::Ref`].
    ///
    /// Note that the key is a component name (matching `^[a-zA-Z0-9\.\-_]+$`), not a media type.
    ///
    /// [media_type]: https://spec.openapis.org/oas/v3.2.0.html#media-type-object
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub media_types: PropMap<String, RefOr<Content>>,

    /// Optional extensions "x-something"
    #[serde(
        skip_serializing_if = "PropMap::is_empty",
        serialize_with = "crate::openapi::map::serialize_json_map",
        flatten
    )]
    pub extensions: PropMap<String, serde_json::Value>,
}

impl Clone for Components {
    fn clone(&self) -> Self {
        Self {
            // A clone is a separate document construction. Do not copy active
            // recursion markers or definitions depending on unfinished parents.
            composition: Default::default(),
            naming: self.naming.clone(),
            schemas: self.composition.clone_schemas(&self.schemas),
            responses: self.responses.clone(),
            parameters: self.parameters.clone(),
            examples: self.examples.clone(),
            request_bodies: self.request_bodies.clone(),
            headers: self.headers.clone(),
            security_schemes: self.security_schemes.clone(),
            links: self.links.clone(),
            callbacks: self.callbacks.clone(),
            path_items: self.path_items.clone(),
            media_types: self.media_types.clone(),
            extensions: self.extensions.clone(),
        }
    }
}

impl Components {
    /// Construct a new empty [`Components`]. This is effectively same as calling
    /// [`Components::default`].
    #[must_use]
    pub fn new() -> Self {
        Default::default()
    }

    /// Configure the [`Namer`](crate::naming::Namer) used to derive schema and operation names
    /// registered in this [`Components`] instance.
    #[must_use]
    pub fn namer(mut self, namer: impl crate::naming::Namer) -> Self {
        self.set_namer(namer);
        self
    }

    /// Replace the [`Namer`](crate::naming::Namer) used by this [`Components`] instance.
    pub fn set_namer(&mut self, namer: impl crate::naming::Namer) {
        self.naming.set_namer(namer);
    }

    /// Borrow this document's [`NameRegistry`](crate::naming::NameRegistry).
    #[must_use]
    pub fn name_registry(&self) -> &crate::naming::NameRegistry {
        &self.naming
    }

    /// Assign (or retrieve the already-assigned) component/operation name for `T`.
    pub fn assign_name<T: 'static>(&mut self, rule: crate::naming::NameRule) -> String {
        self.naming.assign_name::<T>(rule)
    }

    /// Assign (or retrieve the already-assigned) component/operation name for `(type_id,
    /// type_name)`.
    #[doc(hidden)]
    pub fn assign_name_for_type_id(
        &mut self,
        type_id: std::any::TypeId,
        type_name: &'static str,
        rule: crate::naming::NameRule,
    ) -> String {
        self.naming
            .assign_name_for_type_id(type_id, type_name, rule)
    }

    /// Add a [`SecurityScheme`] or [`Ref`](crate::Ref) to [`Components`] and return `Self`.
    ///
    /// Accepts two arguments: the name of the [`SecurityScheme`] (used later when referenced
    /// by [`SecurityRequirement`][requirement]s) and the scheme or reference itself.
    ///
    /// [requirement]: crate::SecurityRequirement
    #[must_use]
    pub fn add_security_scheme<N: Into<String>, S: Into<RefOr<SecurityScheme>>>(
        mut self,
        name: N,
        security_scheme: S,
    ) -> Self {
        self.security_schemes
            .insert(name.into(), security_scheme.into());

        self
    }

    /// Add an iterator of [`SecurityScheme`]s or references to [`Components`].
    ///
    /// Accepts two arguments: the name of the [`SecurityScheme`] (used later when referenced
    /// by [`SecurityRequirement`][requirement]s) and the [`SecurityScheme`] itself.
    ///
    /// [requirement]: crate::SecurityRequirement
    #[must_use]
    pub fn extend_security_schemes<
        I: IntoIterator<Item = (N, S)>,
        N: Into<String>,
        S: Into<RefOr<SecurityScheme>>,
    >(
        mut self,
        schemas: I,
    ) -> Self {
        self.security_schemes.extend(
            schemas
                .into_iter()
                .map(|(name, item)| (name.into(), item.into())),
        );
        self
    }

    /// Add [`Schema`] to [`Components`] and returns `Self`.
    ///
    /// Accepts two arguments where first is name of the schema and second is the schema itself.
    #[must_use]
    pub fn add_schema<S: Into<String>, I: Into<RefOr<Schema>>>(
        mut self,
        name: S,
        schema: I,
    ) -> Self {
        self.schemas.insert(name, schema);
        self
    }

    /// Add [`Schema`]s from iterator.
    ///
    /// # Examples
    /// ```
    /// # use salvo_oapi::{Components, Object, BasicType, Schema};
    /// Components::new().extend_schemas([(
    ///     "Pet",
    ///     Schema::from(
    ///         Object::new()
    ///             .property("name", Object::new().schema_type(BasicType::String))
    ///             .required("name"),
    ///     ),
    /// )]);
    /// ```
    #[must_use]
    pub fn extend_schemas<I, C, S>(mut self, schemas: I) -> Self
    where
        I: IntoIterator<Item = (S, C)>,
        C: Into<RefOr<Schema>>,
        S: Into<String>,
    {
        self.schemas.extend(
            schemas
                .into_iter()
                .map(|(name, schema)| (name.into(), schema.into())),
        );
        self
    }

    /// Add a new response and returns `self`.
    #[must_use]
    pub fn response<S: Into<String>, R: Into<RefOr<Response>>>(
        mut self,
        name: S,
        response: R,
    ) -> Self {
        self.responses.insert(name.into(), response.into());
        self
    }

    /// Extends responses with the contents of an iterator.
    #[must_use]
    pub fn extend_responses<
        I: IntoIterator<Item = (S, R)>,
        S: Into<String>,
        R: Into<RefOr<Response>>,
    >(
        mut self,
        responses: I,
    ) -> Self {
        self.responses.extend(
            responses
                .into_iter()
                .map(|(name, response)| (name.into(), response.into())),
        );
        self
    }

    /// Insert a reusable [`Parameter`] (or a [`Ref`](crate::Ref) to one) and return `self`.
    #[must_use]
    pub fn add_parameter<N: Into<String>, P: Into<RefOr<Parameter>>>(
        mut self,
        name: N,
        parameter: P,
    ) -> Self {
        self.parameters.insert(name.into(), parameter.into());
        self
    }

    /// Insert a reusable [`Example`] (or a [`Ref`](crate::Ref) to one) and return `self`.
    #[must_use]
    pub fn add_example<N: Into<String>, E: Into<RefOr<Example>>>(
        mut self,
        name: N,
        example: E,
    ) -> Self {
        self.examples.insert(name.into(), example.into());
        self
    }

    /// Insert a reusable [`RequestBody`] (or a [`Ref`](crate::Ref) to one) and return `self`.
    #[must_use]
    pub fn add_request_body<N: Into<String>, B: Into<RefOr<RequestBody>>>(
        mut self,
        name: N,
        request_body: B,
    ) -> Self {
        self.request_bodies.insert(name.into(), request_body.into());
        self
    }

    /// Insert a reusable [`Header`] (or a [`Ref`](crate::Ref) to one) and return `self`.
    #[must_use]
    pub fn add_header<N: Into<String>, H: Into<RefOr<Header>>>(
        mut self,
        name: N,
        header: H,
    ) -> Self {
        self.headers.insert(name.into(), header.into());
        self
    }

    /// Insert a reusable [`Link`] (or a [`Ref`](crate::Ref) to one) and return `self`.
    #[must_use]
    pub fn add_link<N: Into<String>, L: Into<RefOr<Link>>>(mut self, name: N, link: L) -> Self {
        self.links.insert(name.into(), link.into());
        self
    }

    /// Insert a reusable [`Callback`] (or a [`Ref`](crate::Ref) to one) and return `self`.
    #[must_use]
    pub fn add_callback<N: Into<String>, C: Into<RefOr<Callback>>>(
        mut self,
        name: N,
        callback: C,
    ) -> Self {
        self.callbacks.insert(name.into(), callback.into());
        self
    }

    /// Insert a reusable [`PathItem`] (or a [`Ref`](crate::Ref) to one) and return `self`.
    ///
    /// Path Item entries in `components.pathItems` were introduced in OpenAPI 3.1 to support
    /// reusable webhooks and shared path operations.
    #[must_use]
    pub fn add_path_item<N: Into<String>, P: Into<RefOr<PathItem>>>(
        mut self,
        name: N,
        path_item: P,
    ) -> Self {
        self.path_items.insert(name.into(), path_item.into());
        self
    }

    /// Insert a reusable media type (or a [`Ref`](crate::Ref) to one) and return `self`.
    ///
    /// Reusable Media Type Objects were introduced in OpenAPI 3.2. `name` is a component name,
    /// not a media type; entries are referenced as
    /// `#/components/mediaTypes/{name}` from a `content` map.
    #[must_use]
    pub fn add_media_type<N: Into<String>, C: Into<RefOr<Content>>>(
        mut self,
        name: N,
        media_type: C,
    ) -> Self {
        self.media_types.insert(name.into(), media_type.into());
        self
    }

    /// Moves all elements from `other` into `self`, leaving `other` empty.
    ///
    /// If a key from `other` is already present in `self`, the existing value is kept and
    /// the duplicate from `other` is dropped.
    pub fn append(&mut self, other: &mut Self) {
        let _ = self.append_with_renames(other);
    }

    pub(crate) fn append_with_renames(&mut self, other: &mut Self) -> BTreeMap<String, String> {
        let existing_schema_names: BTreeSet<String> = self.schemas.keys().cloned().collect();
        let incoming_schema_names: BTreeSet<String> = other.schemas.keys().cloned().collect();
        let renames = self.naming.merge_with_renames(
            &other.naming,
            &existing_schema_names,
            &incoming_schema_names,
        );
        if !renames.is_empty() {
            let old_schemas = std::mem::take(&mut other.schemas.0);
            let mut rebuilt = PropMap::with_capacity(old_schemas.len());
            for (old_name, schema) in old_schemas {
                let target_name = renames.get(&old_name).cloned().unwrap_or(old_name);
                if !self.schemas.contains_key(&target_name) {
                    rebuilt.insert(target_name, schema);
                }
            }
            other.schemas = Schemas(rebuilt);
            rewrite_components_schema_refs(other, &renames);
        }

        other
            .schemas
            .retain(|name, _| !self.schemas.contains_key(name));
        self.schemas.append(&mut other.schemas);

        other
            .responses
            .retain(|name, _| !self.responses.contains_key(name));
        self.responses.append(&mut other.responses);

        other
            .parameters
            .retain(|name, _| !self.parameters.contains_key(name));
        self.parameters.append(&mut other.parameters);

        other
            .examples
            .retain(|name, _| !self.examples.contains_key(name));
        self.examples.append(&mut other.examples);

        other
            .request_bodies
            .retain(|name, _| !self.request_bodies.contains_key(name));
        self.request_bodies.append(&mut other.request_bodies);

        other
            .headers
            .retain(|name, _| !self.headers.contains_key(name));
        self.headers.append(&mut other.headers);

        other
            .security_schemes
            .retain(|name, _| !self.security_schemes.contains_key(name));
        self.security_schemes.append(&mut other.security_schemes);

        other.links.retain(|name, _| !self.links.contains_key(name));
        self.links.append(&mut other.links);

        other
            .callbacks
            .retain(|name, _| !self.callbacks.contains_key(name));
        self.callbacks.append(&mut other.callbacks);

        other
            .path_items
            .retain(|name, _| !self.path_items.contains_key(name));
        self.path_items.append(&mut other.path_items);

        other
            .media_types
            .retain(|name, _| !self.media_types.contains_key(name));
        self.media_types.append(&mut other.media_types);

        other
            .extensions
            .retain(|name, _| !self.extensions.contains_key(name));
        self.extensions.append(&mut other.extensions);

        renames
    }

    /// Add openapi extensions (`x-something`) for [`Components`].
    #[must_use]
    pub fn extensions(mut self, extensions: PropMap<String, serde_json::Value>) -> Self {
        self.extensions = extensions;
        self
    }

    /// Returns `true` if instance contains no elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.schemas.is_empty()
            && self.responses.is_empty()
            && self.parameters.is_empty()
            && self.examples.is_empty()
            && self.request_bodies.is_empty()
            && self.headers.is_empty()
            && self.security_schemes.is_empty()
            && self.links.is_empty()
            && self.callbacks.is_empty()
            && self.path_items.is_empty()
            && self.media_types.is_empty()
            && self.extensions.is_empty()
    }
}

fn rewrite_schema_ref_str(ref_location: &mut String, renames: &BTreeMap<String, String>) {
    let Some(raw) = ref_location.strip_prefix("#/components/schemas/") else {
        return;
    };
    // Only the first pointer token names the component. Preserve nested properties.
    let token = raw.split('/').next().unwrap_or_default();
    let suffix = &raw[token.len()..];
    let decoded = token.replace("~1", "/").replace("~0", "~");
    if let Some(new_name) = renames.get(&decoded) {
        let mut location = crate::Ref::from_schema_name(new_name).ref_location;
        location.push_str(suffix);
        *ref_location = location;
    }
}

fn rewrite_discriminator_target(target: &mut String, renames: &BTreeMap<String, String>) {
    if target.starts_with("#/components/schemas/") {
        rewrite_schema_ref_str(target, renames);
    } else if let Some(new_name) = renames.get(target.as_str()) {
        target.clone_from(new_name);
    }
}

fn rewrite_json_discriminator_object(
    disc_map: &mut serde_json::Map<String, serde_json::Value>,
    renames: &BTreeMap<String, String>,
) {
    for (key, val) in disc_map.iter_mut() {
        if key == "mapping"
            && let serde_json::Value::Object(mapping) = val
        {
            for target in mapping.values_mut() {
                if let serde_json::Value::String(s) = target {
                    rewrite_discriminator_target(s, renames);
                }
            }
        } else if key == "defaultMapping"
            && let serde_json::Value::String(s) = val
        {
            rewrite_discriminator_target(s, renames);
        } else if key != "propertyName" {
            rewrite_json_value_schema_refs(val, renames);
        }
    }
}

fn rewrite_json_value_schema_refs(
    value: &mut serde_json::Value,
    renames: &BTreeMap<String, String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if key == "$ref" {
                    if let serde_json::Value::String(s) = val {
                        rewrite_schema_ref_str(s, renames);
                    }
                } else if key == "discriminator"
                    && let serde_json::Value::Object(disc_map) = val
                    && matches!(
                        disc_map.get("propertyName"),
                        Some(serde_json::Value::String(_))
                    )
                {
                    rewrite_json_discriminator_object(disc_map, renames);
                } else {
                    rewrite_json_value_schema_refs(val, renames);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                rewrite_json_value_schema_refs(item, renames);
            }
        }
        _ => {}
    }
}

pub(super) fn rewrite_extensions_schema_refs(
    extensions: &mut PropMap<String, serde_json::Value>,
    renames: &BTreeMap<String, String>,
) {
    for (key, val) in extensions.iter_mut() {
        if key == "$ref" {
            if let serde_json::Value::String(s) = val {
                rewrite_schema_ref_str(s, renames);
            }
        } else {
            rewrite_json_value_schema_refs(val, renames);
        }
    }
}

fn rewrite_ref(reference: &mut crate::Ref, renames: &BTreeMap<String, String>) {
    rewrite_schema_ref_str(&mut reference.ref_location, renames);
    rewrite_extensions_schema_refs(&mut reference.extensions, renames);
}

fn rewrite_discriminator(
    discriminator: &mut Option<crate::schema::Discriminator>,
    renames: &BTreeMap<String, String>,
) {
    if let Some(disc) = discriminator {
        for target in disc.mapping.values_mut() {
            rewrite_discriminator_target(target, renames);
        }
        if let Some(default_mapping) = &mut disc.default_mapping {
            rewrite_discriminator_target(default_mapping, renames);
        }
        rewrite_extensions_schema_refs(&mut disc.extensions, renames);
    }
}

fn rewrite_ref_or_schema(schema: &mut RefOr<Schema>, renames: &BTreeMap<String, String>) {
    match schema {
        RefOr::Ref(r) => rewrite_ref(r, renames),
        RefOr::Type(s) => rewrite_schema(s, renames),
    }
}

fn rewrite_schema(schema: &mut Schema, renames: &BTreeMap<String, String>) {
    match schema {
        Schema::Boolean(_) => {}
        Schema::OneOf(one_of) => {
            for item in &mut one_of.items {
                rewrite_ref_or_schema(item, renames);
            }
            rewrite_discriminator(&mut one_of.discriminator, renames);
            rewrite_extensions_schema_refs(&mut one_of.extensions, renames);
        }
        Schema::AllOf(all_of) => {
            for item in &mut all_of.items {
                rewrite_ref_or_schema(item, renames);
            }
            rewrite_discriminator(&mut all_of.discriminator, renames);
            rewrite_extensions_schema_refs(&mut all_of.extensions, renames);
        }
        Schema::AnyOf(any_of) => {
            for item in &mut any_of.items {
                rewrite_ref_or_schema(item, renames);
            }
            rewrite_discriminator(&mut any_of.discriminator, renames);
            rewrite_extensions_schema_refs(&mut any_of.extensions, renames);
        }
        Schema::Array(array) => {
            if let crate::schema::ArrayItems::RefOrSchema(item) = &mut array.items {
                rewrite_ref_or_schema(item, renames);
            }
            for item in &mut array.prefix_items {
                rewrite_ref_or_schema(item, renames);
            }
            rewrite_extensions_schema_refs(&mut array.extensions, renames);
        }
        Schema::Object(obj) => {
            for prop in obj.properties.values_mut() {
                rewrite_ref_or_schema(prop, renames);
            }
            if let Some(property_names) = &mut obj.property_names {
                rewrite_ref_or_schema(property_names, renames);
            }
            if let Some(add) = &mut obj.additional_properties
                && let crate::schema::AdditionalProperties::RefOr(inner) = add.as_mut()
            {
                rewrite_ref_or_schema(inner, renames);
            }
            rewrite_extensions_schema_refs(&mut obj.extensions, renames);
        }
    }
}

fn rewrite_encoding(encoding: &mut super::Encoding, renames: &BTreeMap<String, String>) {
    for header in encoding.headers.values_mut() {
        rewrite_header(header, renames);
    }
    for nested in encoding.encoding.values_mut() {
        rewrite_encoding(nested, renames);
    }
    for nested in &mut encoding.prefix_encoding {
        rewrite_encoding(nested, renames);
    }
    if let Some(nested) = &mut encoding.item_encoding {
        rewrite_encoding(nested, renames);
    }
    rewrite_extensions_schema_refs(&mut encoding.extensions, renames);
}

fn rewrite_content(content: &mut Content, renames: &BTreeMap<String, String>) {
    if let Some(schema) = &mut content.schema {
        rewrite_ref_or_schema(schema, renames);
    }
    if let Some(item_schema) = &mut content.item_schema {
        rewrite_ref_or_schema(item_schema, renames);
    }
    for example in content.examples.values_mut() {
        if let RefOr::Ref(r) = example {
            rewrite_ref(r, renames);
        }
    }
    for encoding in content.encoding.values_mut() {
        rewrite_encoding(encoding, renames);
    }
    for encoding in &mut content.prefix_encoding {
        rewrite_encoding(encoding, renames);
    }
    if let Some(encoding) = &mut content.item_encoding {
        rewrite_encoding(encoding, renames);
    }
    rewrite_extensions_schema_refs(&mut content.extensions, renames);
}

fn rewrite_header(header: &mut Header, renames: &BTreeMap<String, String>) {
    if let Some(schema) = &mut header.schema {
        rewrite_ref_or_schema(schema, renames);
    }
    for example in header.examples.values_mut() {
        if let RefOr::Ref(r) = example {
            rewrite_ref(r, renames);
        }
    }
    for content in header.content.values_mut() {
        rewrite_content(content, renames);
    }
    rewrite_extensions_schema_refs(&mut header.extensions, renames);
}

fn rewrite_parameter(param: &mut Parameter, renames: &BTreeMap<String, String>) {
    if let Some(schema) = &mut param.schema {
        rewrite_ref_or_schema(schema, renames);
    }
    for example in param.examples.values_mut() {
        if let RefOr::Ref(r) = example {
            rewrite_ref(r, renames);
        }
    }
    for content in param.content.values_mut() {
        rewrite_content(content, renames);
    }
    rewrite_extensions_schema_refs(&mut param.extensions, renames);
}

fn rewrite_request_body(body: &mut RequestBody, renames: &BTreeMap<String, String>) {
    for content in body.contents.values_mut() {
        rewrite_content(content, renames);
    }
    rewrite_extensions_schema_refs(&mut body.extensions, renames);
}

fn rewrite_response(response: &mut Response, renames: &BTreeMap<String, String>) {
    for content in response.contents.values_mut() {
        rewrite_content(content, renames);
    }
    for header in response.headers.values_mut() {
        rewrite_header(header, renames);
    }
    for link in response.links.values_mut() {
        match link {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(l) => rewrite_extensions_schema_refs(&mut l.extensions, renames),
        }
    }
    rewrite_extensions_schema_refs(&mut response.extensions, renames);
}

fn rewrite_callback(callback: &mut Callback, renames: &BTreeMap<String, String>) {
    for path_item in callback.0.values_mut() {
        rewrite_path_item(path_item, renames);
    }
}

fn rewrite_operation(op: &mut super::Operation, renames: &BTreeMap<String, String>) {
    for param in &mut op.parameters.0 {
        match param {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(p) => rewrite_parameter(p, renames),
        }
    }
    if let Some(body) = &mut op.request_body {
        match body {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(b) => rewrite_request_body(b, renames),
        }
    }
    for resp in op.responses.values_mut() {
        match resp {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(r) => rewrite_response(r, renames),
        }
    }
    for cb in op.callbacks.values_mut() {
        match cb {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(callback) => rewrite_callback(callback, renames),
        }
    }
    rewrite_extensions_schema_refs(&mut op.extensions, renames);
}

fn rewrite_path_item(path_item: &mut PathItem, renames: &BTreeMap<String, String>) {
    for param in &mut path_item.parameters.0 {
        match param {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(p) => rewrite_parameter(p, renames),
        }
    }
    for op in path_item.operations.values_mut() {
        rewrite_operation(op, renames);
    }
    for op in path_item.additional_operations.values_mut() {
        rewrite_operation(op, renames);
    }
    rewrite_extensions_schema_refs(&mut path_item.extensions, renames);
}

fn rewrite_components_schema_refs(components: &mut Components, renames: &BTreeMap<String, String>) {
    for schema in components.schemas.values_mut() {
        rewrite_ref_or_schema(schema, renames);
    }
    for resp in components.responses.values_mut() {
        match resp {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(r) => rewrite_response(r, renames),
        }
    }
    for param in components.parameters.values_mut() {
        match param {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(p) => rewrite_parameter(p, renames),
        }
    }
    for example in components.examples.values_mut() {
        match example {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(e) => rewrite_extensions_schema_refs(&mut e.extensions, renames),
        }
    }
    for body in components.request_bodies.values_mut() {
        match body {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(b) => rewrite_request_body(b, renames),
        }
    }
    for header in components.headers.values_mut() {
        match header {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(h) => rewrite_header(h, renames),
        }
    }
    for scheme in components.security_schemes.values_mut() {
        if let RefOr::Ref(r) = scheme {
            rewrite_ref(r, renames);
        }
    }
    for link in components.links.values_mut() {
        match link {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(l) => rewrite_extensions_schema_refs(&mut l.extensions, renames),
        }
    }
    for cb in components.callbacks.values_mut() {
        match cb {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(callback) => rewrite_callback(callback, renames),
        }
    }
    for path_item in components.path_items.values_mut() {
        match path_item {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(p) => rewrite_path_item(p, renames),
        }
    }
    for media_type in components.media_types.values_mut() {
        match media_type {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(content) => rewrite_content(content, renames),
        }
    }
    rewrite_extensions_schema_refs(&mut components.extensions, renames);
}

pub(super) fn rewrite_paths_schema_refs(
    paths: &mut super::path::Paths,
    renames: &BTreeMap<String, String>,
) {
    for path_item in paths.values_mut() {
        rewrite_path_item(path_item, renames);
    }
    rewrite_extensions_schema_refs(&mut paths.extensions, renames);
}

pub(super) fn rewrite_webhooks_schema_refs(
    webhooks: &mut crate::PathMap<String, RefOr<PathItem>>,
    renames: &BTreeMap<String, String>,
) {
    for path_item in webhooks.values_mut() {
        match path_item {
            RefOr::Ref(r) => rewrite_ref(r, renames),
            RefOr::Type(p) => rewrite_path_item(p, renames),
        }
    }
}

#[cfg(test)]
mod tests {
    use assert_json_diff::assert_json_eq;
    use serde_json::json;

    use super::*;
    use crate::{Operation, ParameterIn, PathItemType, Ref};

    #[test]
    fn empty_components_serializes_with_no_fields() {
        assert_json_eq!(Components::new(), json!({}));
        assert!(Components::new().is_empty());
    }

    #[test]
    fn each_new_field_serializes_under_spec_name() {
        let components = Components::new()
            .add_parameter(
                "PageParam",
                Parameter::new("page").location(ParameterIn::Query),
            )
            .add_example(
                "PetExample",
                RefOr::Ref(Ref::new("#/components/examples/UpstreamPet")),
            )
            .add_request_body("PetBody", RequestBody::new())
            .add_header("X-Rate-Limit", Header::default())
            .add_link("GetPetLink", Link::default())
            .add_callback(
                "OrderShipped",
                Callback::new().path(
                    "{$request.body#/callbackUrl}",
                    PathItem::new(PathItemType::Post, Operation::new()),
                ),
            )
            .add_path_item(
                "PingWebhook",
                PathItem::new(PathItemType::Post, Operation::new()),
            );

        let value = serde_json::to_value(&components).expect("serialize");

        assert!(value.get("parameters").is_some(), "expected parameters");
        assert!(value.get("examples").is_some(), "expected examples");
        assert!(
            value.get("requestBodies").is_some(),
            "expected requestBodies (camelCase)"
        );
        assert!(value.get("headers").is_some(), "expected headers");
        assert!(value.get("links").is_some(), "expected links");
        assert!(value.get("callbacks").is_some(), "expected callbacks");
        assert!(
            value.get("pathItems").is_some(),
            "expected pathItems (camelCase, OAS 3.1)"
        );
    }

    #[test]
    fn is_empty_recognizes_each_new_field() {
        // Adding any one of the new component maps should flip is_empty to false.
        assert!(
            !Components::new()
                .add_parameter("p", Parameter::new("q"))
                .is_empty()
        );
        assert!(
            !Components::new()
                .add_example("e", crate::Example::default())
                .is_empty()
        );
        assert!(
            !Components::new()
                .add_request_body("rb", RequestBody::new())
                .is_empty()
        );
        assert!(
            !Components::new()
                .add_header("h", Header::default())
                .is_empty()
        );
        assert!(!Components::new().add_link("l", Link::default()).is_empty());
        assert!(
            !Components::new()
                .add_callback("cb", Callback::new())
                .is_empty()
        );
        assert!(
            !Components::new()
                .add_path_item("pi", PathItem::new(PathItemType::Get, Operation::new()))
                .is_empty()
        );
    }

    #[test]
    fn append_preserves_self_on_key_collision() {
        let mut a = Components::new().add_parameter("dup", Parameter::new("a_param"));
        let mut b = Components::new()
            .add_parameter("dup", Parameter::new("b_param"))
            .add_parameter("only_b", Parameter::new("b_only_param"));

        a.append(&mut b);

        let dup = a.parameters.get("dup").expect("dup retained");
        match dup {
            RefOr::Type(p) => assert_eq!(p.name, "a_param", "self's value should win on collision"),
            RefOr::Ref(_) => panic!("unexpected ref"),
        }
        assert!(a.parameters.contains_key("only_b"));
    }

    #[test]
    fn merge_and_nest_disambiguate_colliding_schema_names_and_rewrite_refs() {
        struct FirstShared;
        struct SecondShared;

        let mut doc_a = crate::OpenApi::new("Doc A", "1.0.0");
        let name_a = doc_a
            .components
            .naming
            .assign_name::<FirstShared>(crate::naming::NameRule::Force("Shared"));
        assert_eq!(name_a, "Shared");
        doc_a.components.schemas.insert(
            name_a,
            crate::Object::new()
                .property("from_a", crate::Object::with_type(crate::BasicType::String)),
        );
        doc_a.paths.insert(
            "/a",
            PathItem::new(
                PathItemType::Get,
                Operation::new().add_response(
                    "200",
                    Response::new("ok").add_content(
                        "application/json",
                        Content::new(Ref::from_schema_name("Shared")),
                    ),
                ),
            ),
        );

        let mut doc_b = crate::OpenApi::new("Doc B", "1.0.0");
        let name_b = doc_b
            .components
            .naming
            .assign_name::<SecondShared>(crate::naming::NameRule::Force("Shared"));
        assert_eq!(name_b, "Shared");
        doc_b.components.schemas.insert(
            name_b,
            crate::Object::new().property(
                "from_b",
                crate::Object::with_type(crate::BasicType::Integer),
            ),
        );
        doc_b.paths.insert(
            "/b",
            PathItem::new(
                PathItemType::Post,
                Operation::new()
                    .request_body(RequestBody::new().add_content(
                        "application/json",
                        Content::new(Ref::from_schema_name("Shared")),
                    ))
                    .add_response(
                        "200",
                        Response::new("ok").add_content(
                            "application/json",
                            Content::new(Ref::from_schema_name("Shared")),
                        ),
                    ),
            ),
        );

        let nested = doc_a.nest("/v2", doc_b);
        let value = serde_json::to_value(&nested).unwrap();

        assert!(value["components"]["schemas"]["Shared"]["properties"]["from_a"].is_object());
        assert!(value["components"]["schemas"]["Shared2"]["properties"]["from_b"].is_object());
        assert_eq!(
            value["paths"]["/a"]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/Shared"
        );
        assert_eq!(
            value["paths"]["/v2/b"]["post"]["requestBody"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/Shared2"
        );
        assert_eq!(
            value["paths"]["/v2/b"]["post"]["responses"]["200"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/Shared2"
        );
    }

    #[test]
    fn merge_rewrites_refs_in_property_names_content_item_encoding_and_escapes_pointer_chars() {
        use crate::{Encoding, Object};

        struct FirstKey;
        struct SecondKey;

        let mut doc_a = crate::OpenApi::new("Doc A", "1.0.0");
        let name_a = doc_a
            .components
            .naming
            .assign_name::<FirstKey>(crate::naming::NameRule::Force("SharedKey"));
        doc_a.components.schemas.insert(
            name_a,
            Object::with_type(crate::BasicType::String).description("from_a"),
        );

        let mut doc_b = crate::OpenApi::new("Doc B", "1.0.0");
        let name_b = doc_b
            .components
            .naming
            .assign_name::<SecondKey>(crate::naming::NameRule::Force("SharedKey"));
        doc_b.components.schemas.insert(
            name_b,
            Object::with_type(crate::BasicType::String).description("from_b"),
        );
        doc_b.components.schemas.insert(
            "MapHolder",
            Object::new().property_names(Ref::from_schema_name("SharedKey")),
        );

        let param_with_content = Parameter::new("filter")
            .location(ParameterIn::Query)
            .content(
                "application/json",
                Content::new(Ref::from_schema_name("SharedKey")),
            );
        let header_with_content = Header::with_content(
            "application/json",
            Content::new(Ref::from_schema_name("SharedKey")),
        );
        let nested_item_encoding =
            Encoding::default().header("X-Nested", Header::new(Ref::from_schema_name("SharedKey")));
        let item_encoding = Encoding::default()
            .header("X-Item", Header::new(Ref::from_schema_name("SharedKey")))
            .item_encoding(nested_item_encoding);
        let content_with_item_encoding =
            Content::new(Ref::from_schema_name("SharedKey")).item_encoding(item_encoding);

        doc_b.paths.insert(
            "/items",
            PathItem::new(
                PathItemType::Post,
                Operation::new()
                    .add_parameter(param_with_content)
                    .request_body(
                        RequestBody::new()
                            .add_content("multipart/mixed", content_with_item_encoding),
                    )
                    .add_response(
                        "200",
                        Response::new("ok").add_header("X-Meta", header_with_content),
                    ),
            ),
        );

        let merged = doc_a.merge(doc_b);
        let value = serde_json::to_value(&merged).unwrap();

        assert_eq!(
            value["components"]["schemas"]["MapHolder"]["propertyNames"]["$ref"],
            "#/components/schemas/SharedKey2"
        );
        assert_eq!(
            value["paths"]["/items"]["post"]["parameters"][0]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/SharedKey2"
        );
        assert_eq!(
            value["paths"]["/items"]["post"]["responses"]["200"]["headers"]["X-Meta"]["content"]["application/json"]
                ["schema"]["$ref"],
            "#/components/schemas/SharedKey2"
        );
        assert_eq!(
            value["paths"]["/items"]["post"]["requestBody"]["content"]["multipart/mixed"]["itemEncoding"]
                ["headers"]["X-Item"]["schema"]["$ref"],
            "#/components/schemas/SharedKey2"
        );
        assert_eq!(
            value["paths"]["/items"]["post"]["requestBody"]["content"]["multipart/mixed"]["itemEncoding"]
                ["itemEncoding"]["headers"]["X-Nested"]["schema"]["$ref"],
            "#/components/schemas/SharedKey2"
        );

        // Direct-match rename with `/` and `~` must JSON-Pointer-escape the new name.
        let mut renames = BTreeMap::new();
        renames.insert("OldName".to_owned(), "ns/a~b".to_owned());
        let mut ref_loc = "#/components/schemas/OldName".to_owned();
        rewrite_schema_ref_str(&mut ref_loc, &renames);
        assert_eq!(ref_loc, "#/components/schemas/ns~1a~0b");
    }

    #[test]
    fn schema_rename_preserves_nested_pointer_and_distinguishes_literal_escapes() {
        let renames = BTreeMap::from([
            ("a/b".to_owned(), "a/b2".to_owned()),
            ("a~1b".to_owned(), "a~1b2".to_owned()),
        ]);
        for (name, expected) in [("a/b", "a~1b2"), ("a~1b", "a~01b2")] {
            let mut location = Ref::from_schema_name(name).ref_location;
            location.push_str("/properties/x~1y");
            rewrite_schema_ref_str(&mut location, &renames);
            assert_eq!(
                location,
                format!("#/components/schemas/{expected}/properties/x~1y")
            );
        }
    }

    #[test]
    fn json_extension_ref_rewriting_restricts_mapping_to_discriminator_objects() {
        use crate::{BasicType, Object, OpenApi};

        struct FirstShared;
        struct SecondShared;

        let mut doc_a = OpenApi::new("a", "1.0.0");
        let name_a = doc_a
            .components
            .naming
            .assign_name::<FirstShared>(crate::naming::NameRule::Force("Shared"));
        doc_a
            .components
            .schemas
            .insert(name_a, Schema::from(Object::with_type(BasicType::String)));

        let mut holder = Object::with_type(BasicType::Object);
        holder.extensions.insert(
            "not".to_owned(),
            json!({
                "properties": {
                    "mapping": {
                        "properties": {
                            "x": { "$ref": "#/components/schemas/Shared" }
                        }
                    }
                }
            }),
        );
        holder.extensions.insert(
            "x-custom".to_owned(),
            json!({
                "mapping": { "a": "Shared" },
                "defaultMapping": "Shared"
            }),
        );
        holder.extensions.insert(
            "if".to_owned(),
            json!({
                "discriminator": {
                    "propertyName": "kind",
                    "mapping": { "a": "Shared" },
                    "defaultMapping": "#/components/schemas/Shared"
                }
            }),
        );

        let mut doc_b = OpenApi::new("b", "1.0.0");
        let name_b = doc_b
            .components
            .naming
            .assign_name::<SecondShared>(crate::naming::NameRule::Force("Shared"));
        doc_b
            .components
            .schemas
            .insert(name_b, Schema::from(Object::with_type(BasicType::Integer)));
        doc_b
            .components
            .schemas
            .insert("Holder", Schema::from(holder));

        let merged = doc_a.merge(doc_b);
        let value = serde_json::to_value(&merged).unwrap();
        let holder_val = &value["components"]["schemas"]["Holder"];

        // Non-discriminator property named `mapping` must still recurse and rewrite nested `$ref`.
        assert_eq!(
            holder_val["not"]["properties"]["mapping"]["properties"]["x"]["$ref"],
            "#/components/schemas/Shared2"
        );
        // Arbitrary extension maps named `mapping` / `defaultMapping` (without `discriminator` +
        // `propertyName`) must NOT corrupt plain string values matching schema names.
        assert_eq!(holder_val["x-custom"]["mapping"]["a"], "Shared");
        assert_eq!(holder_val["x-custom"]["defaultMapping"], "Shared");
        // Actual `discriminator` object inside an extension schema DOES rewrite `mapping` and
        // `defaultMapping`.
        assert_eq!(holder_val["if"]["discriminator"]["mapping"]["a"], "Shared2");
        assert_eq!(
            holder_val["if"]["discriminator"]["defaultMapping"],
            "#/components/schemas/Shared2"
        );
    }
}
