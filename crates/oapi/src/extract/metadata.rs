//! Runtime `salvo_core::extract::Metadata`-driven OpenAPI argument registration.

use salvo_core::extract::metadata::{
    Field as MetaField, Metadata, Source, SourceFrom, SourceParser,
};

use crate::endpoint::EndpointArgRegister;
use crate::schema::AdditionalProperties;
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
                            existing.contents.insert(mt, content);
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
    /// Field doc-comment description, if present.
    pub description: Option<&'static str>,
    /// Rust `#[deprecated]` marker, if present.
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

    /// Attach a doc-comment description.
    #[must_use]
    pub const fn description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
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
    parser: SourceParser,
}

#[derive(Default)]
struct BodyAccumulator {
    fields: Vec<BodyFieldEntry>,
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
    description: Option<&'static str>,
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
    meta_field: &MetaField,
    oapi_field: &ExtractFieldOapi,
) -> Parameter {
    let mut param = Parameter::new(name.to_owned())
        .location(location)
        .required(required);
    if let Some(desc) = oapi_field.description
        && !desc.is_empty()
    {
        param = param.description(desc);
    }
    if let Some(dep) = oapi_field.deprecated.clone() {
        param = param.deprecated(dep);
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
    let schema = oapi_field
        .param_schema
        .clone()
        .unwrap_or_else(|| Object::new().into());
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
        if existing.schema.is_none() {
            existing.schema = parameter.schema;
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

fn is_flat_form_compatible_schema(components: &Components, schema: &RefOr<Schema>) -> bool {
    let resolved = super::payload::resolve_form_schema(components, schema.clone());
    match resolved {
        RefOr::Type(Schema::Object(obj)) => {
            if !obj.properties.is_empty() || obj.additional_properties.is_some() {
                return false;
            }
            !matches!(&obj.schema_type, SchemaType::Basic(BasicType::Object))
                && !matches!(
                    &obj.schema_type,
                    SchemaType::Array(types) if types.contains(&BasicType::Object)
                )
        }
        RefOr::Type(Schema::Array(_)) => true,
        RefOr::Type(Schema::AnyOf(any_of)) => any_of
            .items
            .iter()
            .all(|item| is_flat_form_compatible_schema(components, item)),
        RefOr::Type(Schema::OneOf(one_of)) => one_of
            .items
            .iter()
            .all(|item| is_flat_form_compatible_schema(components, item)),
        RefOr::Type(Schema::AllOf(all_of)) => all_of
            .items
            .iter()
            .all(|item| is_flat_form_compatible_schema(components, item)),
        RefOr::Type(Schema::Boolean(b)) => b,
        RefOr::Ref(_) => false,
    }
}

#[derive(Copy, Clone, Default)]
struct WalkFlags {
    optional: bool,
    explicit: bool,
    deny_unknown: bool,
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
    let active_explicit = inherited.explicit || container.explicit_oapi;
    let active_deny = inherited.deny_unknown || metadata.deny_unknown_fields;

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
                let child_optional =
                    active_optional || meta_field.is_optional || meta_field.has_default;
                let child_explicit = active_explicit
                    || matches!(oapi_field.oapi_override, ExtractFieldOapiOverride::Explicit);
                walk_container(
                    operation,
                    child_container,
                    &qualified_field,
                    defaults,
                    WalkFlags {
                        optional: child_optional,
                        explicit: child_explicit,
                        deny_unknown: active_deny,
                    },
                    body_acc,
                );
            }
            continue;
        }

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
                if pinned_from == SourceFrom::Body {
                    if active_deny {
                        body_acc.deny_unknown_fields = true;
                    }
                    let parser = metadata
                        .effective_sources(meta_field, inherited_defaults)
                        .iter()
                        .find(|s| s.from == SourceFrom::Body)
                        .map_or(SourceParser::Smart, |s| s.parser);
                    let schema = decorate_body_schema(
                        oapi_field
                            .body_schema
                            .clone()
                            .unwrap_or_else(|| Object::new().into()),
                        oapi_field.description,
                        oapi_field.deprecated.clone(),
                    );
                    body_acc.fields.push(BodyFieldEntry {
                        wire_name,
                        aliases,
                        schema,
                        required: eff_required,
                        parser,
                    });
                } else if pinned_from == SourceFrom::Param {
                    let param = build_parameter(
                        &wire_name,
                        ParameterIn::Path,
                        Required::True,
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
                        meta_field,
                        oapi_field,
                    );
                    insert_or_merge_parameter(operation, param);
                }
                continue;
            }
            ExtractFieldOapiOverride::Explicit | ExtractFieldOapiOverride::None => {}
        }

        let is_explicit = active_explicit
            || matches!(oapi_field.oapi_override, ExtractFieldOapiOverride::Explicit);
        let raw_sources = metadata.effective_sources(meta_field, inherited_defaults);
        let wire_name = metadata.effective_field_name(meta_field).into_owned();
        let aliases = distinct_aliases(&wire_name, &meta_field.aliases);
        let logically_required = metadata.is_field_required(meta_field) && !active_optional;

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
            if !is_explicit {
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
                        oapi_field.description,
                        oapi_field.deprecated.clone(),
                    );
                    body_acc.fields.push(BodyFieldEntry {
                        wire_name,
                        aliases,
                        schema,
                        required: logically_required,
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
                                meta_field,
                                oapi_field,
                            );
                            insert_or_merge_parameter(operation, param);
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
                        oapi_field.description,
                        oapi_field.deprecated.clone(),
                    );
                    body_acc.fields.push(BodyFieldEntry {
                        wire_name: wire_name.clone(),
                        aliases: aliases.clone(),
                        schema,
                        required: false,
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
            explicit: false,
            deny_unknown: false,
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

    if aliased_required_groups.len() == 1 {
        let branches: Vec<serde_json::Value> = aliased_required_groups[0]
            .iter()
            .map(|name| serde_json::json!({ "required": [name] }))
            .collect();
        obj.extensions
            .insert("anyOf".to_owned(), serde_json::Value::Array(branches));
    } else if aliased_required_groups.len() > 1 {
        let clauses: Vec<serde_json::Value> = aliased_required_groups
            .iter()
            .map(|group| {
                let branches: Vec<serde_json::Value> = group
                    .iter()
                    .map(|name| serde_json::json!({ "required": [name] }))
                    .collect();
                serde_json::json!({ "anyOf": branches })
            })
            .collect();
        obj.extensions
            .insert("allOf".to_owned(), serde_json::Value::Array(clauses));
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
        rb.contents.insert(
            "application/json".to_owned(),
            Content::new(body_schema.clone()),
        );
    }
    if emit_form {
        rb.contents.insert(
            "application/x-www-form-urlencoded".to_owned(),
            Content::new(body_schema),
        );
    }
}
