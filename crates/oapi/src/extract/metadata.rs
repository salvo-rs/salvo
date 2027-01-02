//! Runtime `salvo_core::extract::Metadata`-driven OpenAPI argument registration.

use std::collections::{BTreeMap, BTreeSet};

use salvo_core::extract::metadata::{
    Field as MetaField, Metadata, Source, SourceFrom, SourceParser,
};

use crate::endpoint::EndpointArgRegister;
use crate::schema::{AdditionalProperties, AllOf, ArrayItems};
use crate::{
    BasicType, Components, Content, Deprecated, Object, Operation, Parameter, ParameterIn,
    ParameterStyle, RefOr, RequestBody, Required, Schema, SchemaType,
};

/// Default optional registration helper used by [`EndpointArgRegister::register_optional`].
pub fn register_optional_default<T>(
    components: &mut Components,
    operation: &mut Operation,
    arg: &str,
) where
    T: EndpointArgRegister + ?Sized,
{
    let mut scratch = Operation::new();
    T::register(components, &mut scratch, arg);

    for mut entry in scratch.parameters.0 {
        if let RefOr::Type(param) = &mut entry {
            if param.parameter_in == ParameterIn::Path {
                let mut cond_param = param.clone();
                cond_param.required = Required::True;
                operation.record_conditional_path_parameter(
                    vec![cond_param.name.clone()],
                    cond_param,
                    false,
                );
                continue;
            }
            param.required = Required::False;
        }
        operation.parameters.insert(entry);
    }

    if let Some(body) = scratch.request_body {
        match body {
            RefOr::Type(mut rb) => {
                rb.required = Some(Required::False);
                if !matches!(operation.request_body, Some(RefOr::Ref(_))) {
                    if let Some(RefOr::Type(existing)) = operation.request_body.as_mut() {
                        if existing.required != Some(Required::True) {
                            existing.required = Some(Required::False);
                        }
                        for (mt, content) in rb.contents {
                            if let Some(schema) = content.schema {
                                upsert_request_body_media_content(
                                    components, existing, &mt, schema,
                                );
                            } else {
                                existing.contents.entry(mt).or_insert(content);
                            }
                        }
                        if existing.description.is_none() {
                            existing.description = rb.description;
                        }
                    } else {
                        operation.request_body = Some(RefOr::Type(rb));
                    }
                }
            }
            RefOr::Ref(_) => {
                if operation.request_body.is_none() {
                    operation.request_body = Some(body);
                }
            }
        }
    }

    operation
        .extraction_tracker
        .issues
        .extend(scratch.extraction_tracker.issues);
    operation
        .extraction_tracker
        .conditional_path_params
        .extend(scratch.extraction_tracker.conditional_path_params);
}

/// Explicit OpenAPI override configured on an `#[derive(Extractible, EndpointArgRegister)]` field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExtractFieldOapiOverride {
    /// Use strict alignment with runtime extraction rules and emit diagnostics for rules that
    /// OpenAPI cannot accurately express.
    #[default]
    None,
    /// Acknowledge multi-source fallback / alias relaxation (`oapi = "explicit"` /
    /// `oapi(explicit)`), emitting candidate locations as optional without raising a strict-mode
    /// diagnostic.
    Explicit,
    /// Override OpenAPI requiredness without changing the field's extraction location(s)
    /// (`oapi(required = ...)` or `oapi(explicit, required = ...)`).
    Required {
        /// Overridden OpenAPI requiredness for non-path locations.
        required: bool,
        /// Whether `explicit` was also specified.
        explicit: bool,
    },
    /// Omit this field completely from OpenAPI parameters and request body (`oapi = "skip"` /
    /// `oapi(skip)`).
    Skip,
    /// Explicitly document this field at a single OpenAPI location (`oapi(source = "...", required
    /// = ...)`).
    Pin {
        /// Pinned documented extraction location.
        source: SourceFrom,
        /// Optional explicit requiredness override (`None` reuses runtime requiredness).
        required: Option<bool>,
    },
}

/// Per-field OpenAPI schema and override metadata paired with [`salvo_core::extract::Metadata`].
#[derive(Clone, Debug)]
pub struct ExtractFieldOapi {
    /// Declared Rust field name matching [`salvo_core::extract::metadata::Field::decl_name`].
    pub decl_name: &'static str,
    /// Schema used when this field is documented as a path/query/header/cookie parameter.
    pub param_schema: Option<RefOr<Schema>>,
    /// Schema used when this field is documented as a request-body property.
    pub body_schema: Option<RefOr<Schema>>,
    /// Field doc-comment or `#[salvo(schema(description = ...))]` description, if present.
    pub description: Option<String>,
    /// Rust `#[deprecated]` or `#[salvo(schema(deprecated))]` marker, if present.
    pub deprecated: Option<Deprecated>,
    /// Explicit OpenAPI override configured via `#[salvo(extract(..., oapi ...))]`.
    pub oapi_override: ExtractFieldOapiOverride,
    /// Nested container specification when the field uses `#[salvo(extract(flatten))]`.
    pub flattened: Option<ExtractContainerOapi>,
}

impl ExtractFieldOapi {
    /// Construct a new field specification for `decl_name`.
    #[must_use]
    pub const fn new(decl_name: &'static str) -> Self {
        Self {
            decl_name,
            param_schema: None,
            body_schema: None,
            description: None,
            deprecated: None,
            oapi_override: ExtractFieldOapiOverride::None,
            flattened: None,
        }
    }

    /// Attach parameter and body schemas for a leaf field.
    #[must_use]
    pub fn schemas(
        mut self,
        param_schema: impl Into<RefOr<Schema>>,
        body_schema: impl Into<RefOr<Schema>>,
    ) -> Self {
        self.param_schema = Some(param_schema.into());
        self.body_schema = Some(body_schema.into());
        self
    }

    /// Attach a doc-comment or explicit schema description.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Attach a deprecation marker.
    #[must_use]
    pub const fn deprecated(mut self, deprecated: Deprecated) -> Self {
        self.deprecated = Some(deprecated);
        self
    }

    /// Configure an explicit OpenAPI override on this field.
    #[must_use]
    pub const fn oapi_override(mut self, oapi_override: ExtractFieldOapiOverride) -> Self {
        self.oapi_override = oapi_override;
        self
    }

    /// Attach a flattened child container specification.
    #[must_use]
    pub fn flattened(mut self, flattened: ExtractContainerOapi) -> Self {
        self.flattened = Some(flattened);
        self
    }
}

/// Container-level OpenAPI registration descriptor backed by [`salvo_core::extract::Metadata`].
#[derive(Clone, Debug)]
pub struct ExtractContainerOapi {
    /// Runtime extraction metadata returned by [`salvo_core::extract::Extractible::metadata`].
    pub metadata: &'static Metadata,
    /// Whether container-level `#[salvo(extract(..., oapi = "explicit" / oapi(explicit)))]` is
    /// set.
    pub explicit_oapi: bool,
    /// Per-field OpenAPI schema descriptors.
    pub fields: Vec<ExtractFieldOapi>,
}

impl ExtractContainerOapi {
    /// Create a new container descriptor from runtime [`Metadata`].
    #[must_use]
    pub const fn new(metadata: &'static Metadata) -> Self {
        Self {
            metadata,
            explicit_oapi: false,
            fields: Vec::new(),
        }
    }

    /// Set whether container-level explicit OpenAPI mode is enabled.
    #[must_use]
    pub const fn explicit_oapi(mut self, explicit_oapi: bool) -> Self {
        self.explicit_oapi = explicit_oapi;
        self
    }

    /// Set all field descriptors.
    #[must_use]
    pub fn fields(mut self, fields: Vec<ExtractFieldOapi>) -> Self {
        self.fields = fields;
        self
    }
}

/// Trait implemented by `#[derive(EndpointArgRegister)]` to supply per-field schemas alongside
/// [`salvo_core::extract::Extractible::metadata`] (including across `#[salvo(extract(flatten))]`).
pub trait ExtractibleOapi {
    /// Build the [`ExtractContainerOapi`] descriptor for `Self`, registering any referenced
    /// schemas into `components`.
    fn extract_container_oapi(components: &mut Components) -> ExtractContainerOapi;
}

struct BodyFieldEntry {
    wire_name: String,
    aliases: Vec<String>,
    schema: RefOr<Schema>,
    required: bool,
    inner_required: bool,
    parser: SourceParser,
}

struct OptionalFlattenBodyGroup {
    all_names: Vec<String>,
    required_plain: Vec<String>,
    required_aliased: Vec<Vec<String>>,
}

#[derive(Default)]
struct BodyAccumulator {
    fields: Vec<BodyFieldEntry>,
    optional_flatten_groups: Vec<OptionalFlattenBodyGroup>,
    deny_unknown_fields: bool,
    empty_strict_body: bool,
}

fn source_from_label(from: SourceFrom) -> &'static str {
    match from {
        SourceFrom::Param => "param",
        SourceFrom::Query => "query",
        SourceFrom::Header => "header",
        SourceFrom::Cookie => "cookie",
        SourceFrom::Body => "body",
        SourceFrom::Depot => "depot",
        #[allow(unreachable_patterns)]
        _ => "unknown",
    }
}

fn source_from_to_parameter_in(from: SourceFrom) -> Option<ParameterIn> {
    match from {
        SourceFrom::Param => Some(ParameterIn::Path),
        SourceFrom::Query => Some(ParameterIn::Query),
        SourceFrom::Header => Some(ParameterIn::Header),
        SourceFrom::Cookie => Some(ParameterIn::Cookie),
        _ => None,
    }
}

fn decorate_body_schema(
    mut schema: RefOr<Schema>,
    description: Option<&str>,
    deprecated: Option<Deprecated>,
) -> RefOr<Schema> {
    match &mut schema {
        RefOr::Type(Schema::Object(obj)) => {
            if let Some(desc) = description
                && !desc.is_empty()
                && obj.description.is_none()
            {
                obj.description = Some(desc.to_owned());
            }
            if let Some(dep) = deprecated
                && obj.deprecated.is_none()
            {
                obj.deprecated = Some(dep);
            }
        }
        RefOr::Ref(r) => {
            if let Some(desc) = description
                && !desc.is_empty()
                && r.description.is_empty()
            {
                r.description = desc.to_owned();
            }
        }
        _ => {}
    }
    schema
}

fn build_parameter(
    name: &str,
    location: ParameterIn,
    required: Required,
    parser: SourceParser,
    meta_field: &MetaField,
    oapi_field: &ExtractFieldOapi,
) -> Parameter {
    let mut param = Parameter::new(name.to_owned())
        .location(location)
        .required(required);
    if let Some(desc) = oapi_field.description.as_deref()
        && !desc.is_empty()
    {
        param = param.description(desc);
    }
    if let Some(dep) = oapi_field.deprecated.clone() {
        param = param.deprecated(dep);
    }
    let schema = oapi_field
        .param_schema
        .clone()
        .unwrap_or_else(|| Object::new().into());
    if parser == SourceParser::Json
        && matches!(
            location,
            ParameterIn::Query | ParameterIn::Header | ParameterIn::Cookie
        )
    {
        return param.content("application/json", Content::new(schema));
    }
    if let Some(delim) = meta_field.value_delimiter {
        match (location, delim) {
            (ParameterIn::Query, ',') => {
                param = param.style(ParameterStyle::Form).explode(false);
            }
            (ParameterIn::Query, '|') => {
                param = param.style(ParameterStyle::PipeDelimited).explode(false);
            }
            (ParameterIn::Header, ',') => {
                param = param.style(ParameterStyle::Simple);
            }
            _ => {}
        }
    }
    param.schema(schema)
}

fn insert_or_merge_parameter(operation: &mut Operation, parameter: Parameter) {
    if let Some(existing) = operation
        .parameters
        .0
        .iter_mut()
        .find_map(|entry| match entry {
            RefOr::Type(p)
                if p.name == parameter.name && p.parameter_in == parameter.parameter_in =>
            {
                Some(p)
            }
            _ => None,
        })
    {
        if parameter.required == Required::True {
            existing.required = Required::True;
        }
        if existing.description.is_none() {
            existing.description = parameter.description;
        }
        if existing.schema.is_none() && existing.content.is_empty() {
            existing.schema = parameter.schema;
            existing.content = parameter.content;
        }
    } else {
        operation.parameters.insert(parameter);
    }
}

fn distinct_aliases(wire_name: &str, aliases: &[&'static str]) -> Vec<String> {
    let mut out = Vec::new();
    for &alias in aliases {
        if alias != wire_name && !out.iter().any(|existing| existing == alias) {
            out.push(alias.to_owned());
        }
    }
    out
}

/// Look up a `#/components/schemas/<name>` reference in `components.schemas` regardless of
/// documentation annotations (`description` / `summary`) attached to the [`crate::Ref`].
fn lookup_component_schema<'a>(
    components: &'a Components,
    reference: &crate::Ref,
) -> Option<(String, &'a RefOr<Schema>)> {
    let raw_name = reference
        .ref_location
        .strip_prefix("#/components/schemas/")?;
    let decoded = raw_name.replace("~1", "/").replace("~0", "~");
    components
        .schemas
        .get(&decoded)
        .map(|schema| (decoded, schema))
        .or_else(|| {
            components
                .schemas
                .get(raw_name)
                .map(|schema| (raw_name.to_owned(), schema))
        })
}

fn is_scalar_form_compatible_schema(
    components: &Components,
    schema: &RefOr<Schema>,
    visited: &mut BTreeSet<String>,
) -> bool {
    match schema {
        RefOr::Ref(reference) => {
            let Some((name, target)) = lookup_component_schema(components, reference) else {
                return false;
            };
            if !visited.insert(name.clone()) {
                return false;
            }
            let ok = is_scalar_form_compatible_schema(components, target, visited);
            visited.remove(&name);
            ok
        }
        RefOr::Type(Schema::Object(obj)) => {
            if !obj.properties.is_empty()
                || obj.additional_properties.is_some()
                || obj.property_names.is_some()
            {
                return false;
            }
            !matches!(
                &obj.schema_type,
                SchemaType::Basic(BasicType::Object | BasicType::Array)
            ) && !matches!(
                &obj.schema_type,
                SchemaType::Array(types)
                    if types.contains(&BasicType::Object) || types.contains(&BasicType::Array)
            )
        }
        RefOr::Type(Schema::Array(_)) => false,
        RefOr::Type(Schema::AnyOf(any_of)) => {
            !any_of.items.is_empty()
                && any_of
                    .items
                    .iter()
                    .all(|item| is_scalar_form_compatible_schema(components, item, visited))
        }
        RefOr::Type(Schema::OneOf(one_of)) => {
            !one_of.items.is_empty()
                && one_of
                    .items
                    .iter()
                    .all(|item| is_scalar_form_compatible_schema(components, item, visited))
        }
        RefOr::Type(Schema::AllOf(all_of)) => {
            !all_of.items.is_empty()
                && all_of
                    .items
                    .iter()
                    .all(|item| is_scalar_form_compatible_schema(components, item, visited))
        }
        RefOr::Type(Schema::Boolean(b)) => *b,
    }
}

fn is_flat_form_compatible_schema_inner(
    components: &Components,
    schema: &RefOr<Schema>,
    visited: &mut BTreeSet<String>,
) -> bool {
    match schema {
        RefOr::Ref(reference) => {
            let Some((name, target)) = lookup_component_schema(components, reference) else {
                return false;
            };
            if !visited.insert(name.clone()) {
                return false;
            }
            let ok = is_flat_form_compatible_schema_inner(components, target, visited);
            visited.remove(&name);
            ok
        }
        RefOr::Type(Schema::Array(array)) => {
            let prefix_ok = array
                .prefix_items
                .iter()
                .all(|item| is_scalar_form_compatible_schema(components, item, visited));
            let items_ok = match &array.items {
                ArrayItems::RefOrSchema(item) => {
                    is_scalar_form_compatible_schema(components, item, visited)
                }
                ArrayItems::False => !array.prefix_items.is_empty(),
            };
            prefix_ok && items_ok
        }
        RefOr::Type(Schema::AnyOf(any_of)) => {
            !any_of.items.is_empty()
                && any_of
                    .items
                    .iter()
                    .all(|item| is_flat_form_compatible_schema_inner(components, item, visited))
        }
        RefOr::Type(Schema::OneOf(one_of)) => {
            !one_of.items.is_empty()
                && one_of
                    .items
                    .iter()
                    .all(|item| is_flat_form_compatible_schema_inner(components, item, visited))
        }
        RefOr::Type(Schema::AllOf(all_of)) => {
            !all_of.items.is_empty()
                && all_of
                    .items
                    .iter()
                    .all(|item| is_flat_form_compatible_schema_inner(components, item, visited))
        }
        other => is_scalar_form_compatible_schema(components, other, visited),
    }
}

fn is_flat_form_compatible_schema(components: &Components, schema: &RefOr<Schema>) -> bool {
    let mut visited = BTreeSet::new();
    is_flat_form_compatible_schema_inner(components, schema, &mut visited)
}

fn is_mergeable_body_object(obj: &Object) -> bool {
    matches!(
        &obj.schema_type,
        SchemaType::Basic(BasicType::Object) | SchemaType::AnyValue
    ) && obj.enum_values.is_none()
}

fn merge_dependent_required_ext(
    target_extensions: &mut crate::PropMap<String, serde_json::Value>,
    incoming_dep_req: &serde_json::Value,
) {
    let Some(incoming_map) = incoming_dep_req.as_object() else {
        return;
    };
    let entry = target_extensions
        .entry("dependentRequired".to_owned())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(target_map) = entry.as_object_mut() else {
        return;
    };
    for (trigger, deps_val) in incoming_map {
        let Some(deps_arr) = deps_val.as_array() else {
            continue;
        };
        let target_arr_val = target_map
            .entry(trigger.clone())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let Some(target_arr) = target_arr_val.as_array_mut() {
            for dep in deps_arr {
                if !target_arr.contains(dep) {
                    target_arr.push(dep.clone());
                }
            }
        }
    }
}

fn collect_object_constraint_clauses(
    extensions: &mut crate::PropMap<String, serde_json::Value>,
) -> Vec<serde_json::Value> {
    let mut clauses = Vec::new();
    if let Some(all_of) = extensions.remove("allOf")
        && let Some(items) = all_of.as_array()
    {
        clauses.extend(items.iter().cloned());
    }
    if let Some(any_of) = extensions.remove("anyOf") {
        clauses.push(serde_json::json!({ "anyOf": any_of }));
    }
    clauses
}

/// Merge two request-body schemas registered for the same media type across multiple endpoint
/// arguments without clobbering earlier body fields or constraints.
pub(crate) fn merge_body_media_schemas(
    components: &Components,
    left: RefOr<Schema>,
    right: RefOr<Schema>,
) -> RefOr<Schema> {
    let left_resolved = super::payload::resolve_form_schema(components, left.clone());
    let right_resolved = super::payload::resolve_form_schema(components, right.clone());
    if let (RefOr::Type(Schema::Object(left_box)), RefOr::Type(Schema::Object(right_box))) =
        (&left_resolved, &right_resolved)
        && is_mergeable_body_object(left_box)
        && is_mergeable_body_object(right_box)
    {
        let mut merged = (**left_box).clone();
        let mut incoming = (**right_box).clone();
        if matches!(merged.schema_type, SchemaType::AnyValue) {
            merged.schema_type = incoming.schema_type.clone();
        }
        for (name, prop_schema) in incoming.properties {
            let combined = match merged.properties.get(&name).cloned() {
                Some(existing) if existing != prop_schema => {
                    AllOf::new().item(existing).item(prop_schema).into()
                }
                _ => prop_schema,
            };
            merged.properties.insert(name, combined);
        }
        merged.required.extend(incoming.required);
        if merged.additional_properties.is_none() {
            merged.additional_properties = incoming.additional_properties;
        }
        if merged.description.is_none() {
            merged.description = incoming.description;
        }

        if let Some(dep_req) = incoming.extensions.remove("dependentRequired") {
            merge_dependent_required_ext(&mut merged.extensions, &dep_req);
        }
        let mut clauses = collect_object_constraint_clauses(&mut merged.extensions);
        clauses.extend(collect_object_constraint_clauses(&mut incoming.extensions));
        if clauses.len() == 1
            && let Some(any_of) = clauses[0].get("anyOf")
        {
            merged.extensions.insert("anyOf".to_owned(), any_of.clone());
        } else if !clauses.is_empty() {
            merged
                .extensions
                .insert("allOf".to_owned(), serde_json::Value::Array(clauses));
        }
        for (ext_k, ext_v) in incoming.extensions {
            merged.extensions.entry(ext_k).or_insert(ext_v);
        }
        return RefOr::Type(Schema::Object(Box::new(merged)));
    }
    AllOf::new().item(left).item(right).into()
}

pub(crate) fn upsert_request_body_media_content(
    components: &Components,
    rb: &mut RequestBody,
    media_type: &str,
    schema: RefOr<Schema>,
) {
    let content = rb.contents.entry(media_type.to_owned()).or_default();
    content.schema = Some(match content.schema.take() {
        Some(existing) => merge_body_media_schemas(components, existing, schema),
        None => schema,
    });
}

#[derive(Copy, Clone, Default)]
struct WalkFlags {
    optional: bool,
    inner_optional: bool,
    explicit: bool,
    deny_unknown: bool,
    defaults_suppressed: bool,
}

fn walk_container(
    operation: &mut Operation,
    container: &ExtractContainerOapi,
    prefix: &str,
    inherited_defaults: &[Source],
    inherited: WalkFlags,
    body_acc: &mut BodyAccumulator,
) {
    let metadata = container.metadata;
    let defaults = metadata.effective_default_sources(inherited_defaults);
    let active_optional = inherited.optional || metadata.serde_default;
    let active_inner_optional = inherited.inner_optional || metadata.serde_default;
    let active_explicit = inherited.explicit || container.explicit_oapi;
    let active_deny = inherited.deny_unknown || metadata.deny_unknown_fields;
    let active_defaults_suppressed = metadata.default_sources.is_empty()
        && (inherited.defaults_suppressed || !metadata.inherit_default_sources);

    if active_deny
        && !metadata.has_leaf_fields()
        && defaults.iter().any(|s| s.from == SourceFrom::Body)
    {
        body_acc.deny_unknown_fields = true;
        if !active_optional {
            body_acc.empty_strict_body = true;
        }
    }

    for meta_field in &metadata.fields {
        let Some(oapi_field) = container
            .fields
            .iter()
            .find(|f| f.decl_name == meta_field.decl_name)
        else {
            continue;
        };

        let qualified_field = if prefix.is_empty() {
            format!("{}::{}", metadata.name, meta_field.decl_name)
        } else {
            format!("{prefix}.{}", meta_field.decl_name)
        };

        if meta_field.flatten {
            if matches!(oapi_field.oapi_override, ExtractFieldOapiOverride::Skip) {
                continue;
            }
            if let Some(child_container) = &oapi_field.flattened {
                let is_newly_optional_flatten = !active_optional
                    && meta_field.is_optional
                    && !meta_field.has_default
                    && !child_container.metadata.serde_default;
                let child_optional =
                    active_optional || meta_field.is_optional || meta_field.has_default;
                let child_inner_optional = if is_newly_optional_flatten {
                    false
                } else {
                    active_inner_optional || meta_field.has_default
                };
                let child_explicit = active_explicit
                    || matches!(
                        oapi_field.oapi_override,
                        ExtractFieldOapiOverride::Explicit
                            | ExtractFieldOapiOverride::Required {
                                required: false,
                                ..
                            }
                            | ExtractFieldOapiOverride::Required { explicit: true, .. }
                    );
                let child_defaults =
                    metadata.flattened_field_defaults(meta_field, inherited_defaults);
                let child_defaults_suppressed = active_defaults_suppressed
                    || !meta_field.inherit_default_sources
                    || !child_container.metadata.inherit_default_sources;
                let start_idx = body_acc.fields.len();
                walk_container(
                    operation,
                    child_container,
                    &qualified_field,
                    child_defaults,
                    WalkFlags {
                        optional: child_optional,
                        inner_optional: child_inner_optional,
                        explicit: child_explicit,
                        deny_unknown: active_deny,
                        defaults_suppressed: child_defaults_suppressed,
                    },
                    body_acc,
                );
                if is_newly_optional_flatten && body_acc.fields.len() > start_idx {
                    let slice = &body_acc.fields[start_idx..];
                    let mut all_names = Vec::new();
                    let mut required_plain = Vec::new();
                    let mut required_aliased = Vec::new();
                    for entry in slice {
                        if !all_names.contains(&entry.wire_name) {
                            all_names.push(entry.wire_name.clone());
                        }
                        for alias in &entry.aliases {
                            if !all_names.contains(alias) {
                                all_names.push(alias.clone());
                            }
                        }
                        if entry.inner_required {
                            if entry.aliases.is_empty() {
                                if !required_plain.contains(&entry.wire_name) {
                                    required_plain.push(entry.wire_name.clone());
                                }
                            } else {
                                let mut grp = Vec::with_capacity(1 + entry.aliases.len());
                                grp.push(entry.wire_name.clone());
                                grp.extend(entry.aliases.iter().cloned());
                                required_aliased.push(grp);
                            }
                        }
                    }
                    if (!required_plain.is_empty() || !required_aliased.is_empty())
                        && all_names.len() >= 2
                    {
                        body_acc
                            .optional_flatten_groups
                            .push(OptionalFlattenBodyGroup {
                                all_names,
                                required_plain,
                                required_aliased,
                            });
                    }
                }
            }
            continue;
        }

        let mut required_override: Option<bool> = None;
        let mut field_explicit = false;
        match oapi_field.oapi_override {
            ExtractFieldOapiOverride::Skip => continue,
            ExtractFieldOapiOverride::Pin {
                source: pinned_from,
                required: pinned_req,
            } => {
                let wire_name = metadata.effective_field_name(meta_field).into_owned();
                let aliases = distinct_aliases(&wire_name, &meta_field.aliases);
                let eff_required = match pinned_from {
                    SourceFrom::Param => true,
                    _ => pinned_req.unwrap_or_else(|| {
                        metadata.is_field_required(meta_field) && !active_optional
                    }),
                };
                let inner_req = match pinned_from {
                    SourceFrom::Param => true,
                    _ => pinned_req.unwrap_or_else(|| {
                        metadata.is_field_required(meta_field) && !active_inner_optional
                    }),
                };
                let pinned_parser = metadata
                    .effective_sources(meta_field, inherited_defaults)
                    .iter()
                    .find(|s| s.from == pinned_from)
                    .map_or(SourceParser::Smart, |s| s.parser);
                if pinned_from == SourceFrom::Body {
                    if active_deny {
                        body_acc.deny_unknown_fields = true;
                    }
                    let schema = decorate_body_schema(
                        oapi_field
                            .body_schema
                            .clone()
                            .unwrap_or_else(|| Object::new().into()),
                        oapi_field.description.as_deref(),
                        oapi_field.deprecated.clone(),
                    );
                    body_acc.fields.push(BodyFieldEntry {
                        wire_name,
                        aliases,
                        schema,
                        required: eff_required,
                        inner_required: inner_req,
                        parser: pinned_parser,
                    });
                } else if pinned_from == SourceFrom::Param {
                    let param = build_parameter(
                        &wire_name,
                        ParameterIn::Path,
                        Required::True,
                        pinned_parser,
                        meta_field,
                        oapi_field,
                    );
                    if aliases.is_empty() {
                        insert_or_merge_parameter(operation, param);
                    } else {
                        let mut candidates = vec![wire_name];
                        candidates.extend(aliases);
                        operation.record_conditional_path_parameter(candidates, param, true);
                    }
                } else if let Some(loc) = source_from_to_parameter_in(pinned_from) {
                    let param = build_parameter(
                        &wire_name,
                        loc,
                        eff_required.into(),
                        pinned_parser,
                        meta_field,
                        oapi_field,
                    );
                    insert_or_merge_parameter(operation, param);
                }
                continue;
            }
            ExtractFieldOapiOverride::Explicit => {
                field_explicit = true;
            }
            ExtractFieldOapiOverride::Required { required, explicit } => {
                required_override = Some(required);
                field_explicit = explicit || !required;
            }
            ExtractFieldOapiOverride::None => {}
        }

        let is_explicit = active_explicit || field_explicit;
        let raw_sources = metadata.effective_sources(meta_field, inherited_defaults);
        let wire_name = metadata.effective_field_name(meta_field).into_owned();
        let aliases = distinct_aliases(&wire_name, &meta_field.aliases);
        let base_required = metadata.is_field_required(meta_field) && !active_optional;
        let logically_required = match required_override {
            Some(req) if !active_optional => req,
            Some(false) => false,
            _ => base_required,
        };
        let inner_logically_required = match required_override {
            Some(req) if !active_inner_optional => req,
            Some(false) => false,
            _ => metadata.is_field_required(meta_field) && !active_inner_optional,
        };

        let mut unique_sources: Vec<Source> = Vec::with_capacity(raw_sources.len());
        for src in raw_sources {
            if !unique_sources
                .iter()
                .any(|existing| existing.from == src.from)
            {
                unique_sources.push(*src);
            }
        }

        if unique_sources.is_empty() {
            let intentionally_isolated_optional =
                active_defaults_suppressed && !metadata.is_field_required(meta_field);
            if !is_explicit && !intentionally_isolated_optional {
                operation.record_extraction_issue(
                    qualified_field,
                    format!(
                        "field `{wire_name}` has no extraction source (`source(...)` or container `default_source(...)`)"
                    ),
                    Vec::new(),
                    false,
                );
            }
            continue;
        }

        if unique_sources.len() == 1 {
            let src = unique_sources[0];
            match src.from {
                SourceFrom::Depot => {}
                SourceFrom::Param => {
                    let param = build_parameter(
                        &wire_name,
                        ParameterIn::Path,
                        Required::True,
                        src.parser,
                        meta_field,
                        oapi_field,
                    );
                    if aliases.is_empty() {
                        insert_or_merge_parameter(operation, param);
                    } else {
                        let mut candidates = vec![wire_name];
                        candidates.extend(aliases);
                        operation.record_conditional_path_parameter(candidates, param, true);
                    }
                }
                SourceFrom::Body => {
                    if active_deny {
                        body_acc.deny_unknown_fields = true;
                    }
                    let schema = decorate_body_schema(
                        oapi_field
                            .body_schema
                            .clone()
                            .unwrap_or_else(|| Object::new().into()),
                        oapi_field.description.as_deref(),
                        oapi_field.deprecated.clone(),
                    );
                    body_acc.fields.push(BodyFieldEntry {
                        wire_name,
                        aliases,
                        schema,
                        required: logically_required,
                        inner_required: inner_logically_required,
                        parser: src.parser,
                    });
                }
                other => {
                    if let Some(loc) = source_from_to_parameter_in(other) {
                        if aliases.is_empty() {
                            let param = build_parameter(
                                &wire_name,
                                loc,
                                logically_required.into(),
                                src.parser,
                                meta_field,
                                oapi_field,
                            );
                            insert_or_merge_parameter(operation, param);
                        } else if required_override == Some(true) && !active_optional {
                            // Explicit `oapi(required = true)` on a single-source aliased parameter
                            // pins the primary wire name as required while documenting aliases as
                            // optional.
                            insert_or_merge_parameter(
                                operation,
                                build_parameter(
                                    &wire_name,
                                    loc,
                                    Required::True,
                                    src.parser,
                                    meta_field,
                                    oapi_field,
                                ),
                            );
                            for alias in &aliases {
                                insert_or_merge_parameter(
                                    operation,
                                    build_parameter(
                                        alias,
                                        loc,
                                        Required::False,
                                        src.parser,
                                        meta_field,
                                        oapi_field,
                                    ),
                                );
                            }
                        } else {
                            // Never mark both primary name and aliases as required.
                            let mut param_names = Vec::with_capacity(1 + aliases.len());
                            param_names.push(wire_name.clone());
                            insert_or_merge_parameter(
                                operation,
                                build_parameter(
                                    &wire_name,
                                    loc,
                                    Required::False,
                                    src.parser,
                                    meta_field,
                                    oapi_field,
                                ),
                            );
                            for alias in &aliases {
                                param_names.push(alias.clone());
                                insert_or_merge_parameter(
                                    operation,
                                    build_parameter(
                                        alias,
                                        loc,
                                        Required::False,
                                        src.parser,
                                        meta_field,
                                        oapi_field,
                                    ),
                                );
                            }
                            if logically_required && !is_explicit {
                                operation.record_extraction_issue(
                                    qualified_field,
                                    format!(
                                        "required `{}` parameter `{wire_name}` defines aliases {:?}, which OpenAPI Parameter Objects cannot express as an `anyOf`/`oneOf` requirement",
                                        source_from_label(other),
                                        aliases
                                    ),
                                    param_names,
                                    false,
                                );
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Multi-source fallback chain on a single field:
        // emit all HTTP candidate locations with `required: false` (never marking every candidate
        // required), and report unrepresentable fallback semantics unless explicitly declared.
        let has_depot = unique_sources.iter().any(|s| s.from == SourceFrom::Depot);
        let has_param = unique_sources.iter().any(|s| s.from == SourceFrom::Param);
        let http_sources: Vec<Source> = unique_sources
            .iter()
            .copied()
            .filter(|s| s.from != SourceFrom::Depot)
            .collect();

        let mut touched_params = Vec::new();
        let mut touches_body = false;

        for src in &http_sources {
            match src.from {
                SourceFrom::Param => {
                    let param = build_parameter(
                        &wire_name,
                        ParameterIn::Path,
                        Required::True,
                        src.parser,
                        meta_field,
                        oapi_field,
                    );
                    let mut candidates = vec![wire_name.clone()];
                    candidates.extend(aliases.iter().cloned());
                    for c in &candidates {
                        if !touched_params.contains(c) {
                            touched_params.push(c.clone());
                        }
                    }
                    operation.record_conditional_path_parameter(candidates, param, false);
                }
                SourceFrom::Body => {
                    touches_body = true;
                    if active_deny {
                        body_acc.deny_unknown_fields = true;
                    }
                    let schema = decorate_body_schema(
                        oapi_field
                            .body_schema
                            .clone()
                            .unwrap_or_else(|| Object::new().into()),
                        oapi_field.description.as_deref(),
                        oapi_field.deprecated.clone(),
                    );
                    body_acc.fields.push(BodyFieldEntry {
                        wire_name: wire_name.clone(),
                        aliases: aliases.clone(),
                        schema,
                        required: false,
                        inner_required: false,
                        parser: src.parser,
                    });
                }
                other => {
                    if let Some(loc) = source_from_to_parameter_in(other) {
                        if !touched_params.contains(&wire_name) {
                            touched_params.push(wire_name.clone());
                        }
                        insert_or_merge_parameter(
                            operation,
                            build_parameter(
                                &wire_name,
                                loc,
                                Required::False,
                                src.parser,
                                meta_field,
                                oapi_field,
                            ),
                        );
                        for alias in &aliases {
                            if !touched_params.contains(alias) {
                                touched_params.push(alias.clone());
                            }
                            insert_or_merge_parameter(
                                operation,
                                build_parameter(
                                    alias,
                                    loc,
                                    Required::False,
                                    src.parser,
                                    meta_field,
                                    oapi_field,
                                ),
                            );
                        }
                    }
                }
            }
        }

        if !is_explicit {
            let chain_desc = unique_sources
                .iter()
                .map(|s| source_from_label(s.from))
                .collect::<Vec<_>>()
                .join(" -> ");
            if has_depot && !http_sources.is_empty() {
                operation.record_extraction_issue(
                    qualified_field,
                    format!(
                        "field `{wire_name}` falls back across `{chain_desc}` mixing server-internal `depot` state with HTTP sources"
                    ),
                    touched_params,
                    touches_body,
                );
            } else if has_param {
                operation.record_extraction_issue(
                    qualified_field,
                    format!(
                        "field `{wire_name}` uses `param` (`in: path`) in multi-source fallback `{chain_desc}`, which OpenAPI cannot make conditional"
                    ),
                    touched_params,
                    touches_body,
                );
            } else if http_sources.len() > 1 && logically_required {
                operation.record_extraction_issue(
                    qualified_field,
                    format!(
                        "required field `{wire_name}` falls back across multiple HTTP locations (`{chain_desc}`), which OpenAPI cannot express without relaxing individual locations to optional"
                    ),
                    touched_params,
                    touches_body,
                );
            }
        }
    }
}

/// Register an [`ExtractContainerOapi`] (backed by [`salvo_core::extract::Metadata`]) onto an
/// [`Operation`].
pub fn register_extractible_metadata(
    components: &mut Components,
    operation: &mut Operation,
    container: &ExtractContainerOapi,
    outer_optional: bool,
) {
    let mut body_acc = BodyAccumulator::default();
    walk_container(
        operation,
        container,
        "",
        &[],
        WalkFlags {
            optional: outer_optional,
            inner_optional: outer_optional,
            explicit: false,
            deny_unknown: false,
            defaults_suppressed: false,
        },
        &mut body_acc,
    );

    if body_acc.fields.is_empty() && !body_acc.empty_strict_body {
        return;
    }

    let mut obj = Object::with_type(BasicType::Object);
    let mut aliased_required_groups: Vec<Vec<String>> = Vec::new();
    let mut any_unconditional_required = body_acc.empty_strict_body;
    let mut has_multimap = false;
    let mut has_json = false;
    let mut has_smart = false;
    let mut all_form_compatible = true;

    for entry in &body_acc.fields {
        match entry.parser {
            SourceParser::MultiMap => has_multimap = true,
            SourceParser::Json => has_json = true,
            _ => has_smart = true,
        }
        if !is_flat_form_compatible_schema(components, &entry.schema) {
            all_form_compatible = false;
        }
        obj.properties
            .insert(entry.wire_name.clone(), entry.schema.clone());
        for alias in &entry.aliases {
            obj.properties
                .entry(alias.clone())
                .or_insert_with(|| entry.schema.clone());
        }
        if entry.required {
            any_unconditional_required = true;
            if entry.aliases.is_empty() {
                obj.required.insert(entry.wire_name.clone());
            } else {
                let mut group = Vec::with_capacity(1 + entry.aliases.len());
                group.push(entry.wire_name.clone());
                group.extend(entry.aliases.iter().cloned());
                aliased_required_groups.push(group);
            }
        }
    }

    if body_acc.deny_unknown_fields {
        obj = obj.additional_properties(AdditionalProperties::FreeForm(false));
    }

    let mut dependent_required: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut extra_clauses: Vec<serde_json::Value> = Vec::new();
    for group in &body_acc.optional_flatten_groups {
        for trigger in &group.all_names {
            let deps: Vec<String> = group
                .required_plain
                .iter()
                .filter(|req| *req != trigger)
                .cloned()
                .collect();
            if !deps.is_empty() {
                let list = dependent_required.entry(trigger.clone()).or_default();
                for dep in deps {
                    if !list.contains(&dep) {
                        list.push(dep);
                    }
                }
            }
        }
        for alias_group in &group.required_aliased {
            let other_triggers: Vec<&String> = group
                .all_names
                .iter()
                .filter(|name| !alias_group.contains(name))
                .collect();
            if !other_triggers.is_empty() {
                let mut branches: Vec<serde_json::Value> =
                    Vec::with_capacity(1 + alias_group.len());
                let trigger_reqs: Vec<serde_json::Value> = other_triggers
                    .into_iter()
                    .map(|t| serde_json::json!({ "required": [t] }))
                    .collect();
                branches.push(serde_json::json!({
                    "not": { "anyOf": trigger_reqs }
                }));
                for cand in alias_group {
                    branches.push(serde_json::json!({ "required": [cand] }));
                }
                extra_clauses.push(serde_json::json!({ "anyOf": branches }));
            }
        }
    }

    if !dependent_required.is_empty() {
        let mut map = serde_json::Map::with_capacity(dependent_required.len());
        for (k, v) in dependent_required {
            map.insert(
                k,
                serde_json::Value::Array(v.into_iter().map(serde_json::Value::String).collect()),
            );
        }
        obj.extensions.insert(
            "dependentRequired".to_owned(),
            serde_json::Value::Object(map),
        );
    }

    for group in &aliased_required_groups {
        let branches: Vec<serde_json::Value> = group
            .iter()
            .map(|name| serde_json::json!({ "required": [name] }))
            .collect();
        extra_clauses.push(serde_json::json!({ "anyOf": branches }));
    }
    if extra_clauses.len() == 1
        && let Some(any_of) = extra_clauses[0].get("anyOf")
    {
        obj.extensions.insert("anyOf".to_owned(), any_of.clone());
    } else if !extra_clauses.is_empty() {
        obj.extensions
            .insert("allOf".to_owned(), serde_json::Value::Array(extra_clauses));
    }

    let body_schema = RefOr::Type(Schema::Object(Box::new(obj)));
    let required = if !outer_optional && any_unconditional_required {
        Required::True
    } else {
        Required::False
    };

    let emit_json = !has_multimap && (has_json || has_smart || body_acc.fields.is_empty());
    let emit_form = has_multimap || (!has_json && has_smart && all_form_compatible);

    if matches!(operation.request_body, Some(RefOr::Ref(_))) {
        return;
    }

    if emit_form {
        #[cfg(feature = "multipart")]
        {
            let _ =
                super::payload::register_form_schema(components, operation, body_schema.clone());
        }
    }

    let rb = match operation
        .request_body
        .get_or_insert_with(|| RequestBody::new().into())
    {
        RefOr::Type(rb) => rb,
        RefOr::Ref(_) => return,
    };

    if required == Required::True {
        rb.required = Some(Required::True);
    } else {
        rb.required.get_or_insert(Required::False);
    }

    if emit_json {
        upsert_request_body_media_content(components, rb, "application/json", body_schema.clone());
    }
    if emit_form {
        upsert_request_body_media_content(
            components,
            rb,
            "application/x-www-form-urlencoded",
            body_schema,
        );
    }
}
