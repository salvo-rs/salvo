//! Implements [OpenAPI Operation Object][operation] types.
//!
//! [operation]: https://spec.openapis.org/oas/latest.html#operation-object
use std::ops::{Deref, DerefMut};

use serde::{Deserialize, Serialize};

use super::callback::Callback;
use super::request_body::RequestBody;
use super::response::{Response, Responses};
use super::schema::{AnyOf, Schema};
use super::{Deprecated, ExternalDocs, RefOr, SecurityRequirement, Server};
use crate::{Parameter, Parameters, PathItemType, PropMap, Servers};

/// Nonserialized provenance is a generation cache, not part of operation value equality.
#[derive(Clone, Debug, Default)]
pub(crate) struct AutoOperationId(Option<(String, String)>);
impl PartialEq for AutoOperationId {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// Nonserialized payload response templates inferred from `(StatusCode, T)` and
/// `Problem<Extensions>` so multiple branches merge cleanly and explicit
/// `status_codes(...)` filters preserve both success and problem schemas.
#[derive(Clone, Debug, Default)]
pub(crate) struct StatusTupleResponse {
    pub(crate) tuple: Option<RefOr<Response>>,
    pub(crate) problem: Option<RefOr<Response>>,
    pub(crate) redirect: Option<RefOr<Response>>,
    pub(crate) auto_default: Option<RefOr<Response>>,
    pub(crate) explicit_codes: std::collections::HashSet<String>,
}
impl PartialEq for StatusTupleResponse {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

fn merge_content_schemas(
    left: Option<RefOr<Schema>>,
    right: Option<RefOr<Schema>>,
) -> Option<RefOr<Schema>> {
    match (left, right) {
        (Some(left), Some(right)) if left == right => Some(left),
        (Some(RefOr::Type(Schema::AnyOf(mut any_of))), Some(right)) => {
            if !any_of.items.contains(&right) {
                any_of.items.push(right);
            }
            Some(RefOr::Type(Schema::AnyOf(any_of)))
        }
        (Some(left), Some(RefOr::Type(Schema::AnyOf(right)))) => {
            let mut any_of = AnyOf::new().item(left);
            for item in right.items {
                if !any_of.items.contains(&item) {
                    any_of.items.push(item);
                }
            }
            Some(RefOr::Type(Schema::AnyOf(any_of)))
        }
        (Some(left), Some(right)) => Some(AnyOf::new().item(left).item(right).into()),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

fn decode_json_pointer_token(token: &str) -> std::borrow::Cow<'_, str> {
    if token.contains('~') {
        std::borrow::Cow::Owned(token.replace("~1", "/").replace("~0", "~"))
    } else {
        std::borrow::Cow::Borrowed(token)
    }
}

fn resolve_response_ref(
    entry: &RefOr<Response>,
    components: &crate::Components,
) -> Option<Response> {
    let mut current = entry;
    let mut override_description: Option<&str> = None;
    for _ in 0..16 {
        match current {
            RefOr::Type(res) => {
                let mut cloned = res.clone();
                if let Some(desc) = override_description
                    && !desc.is_empty()
                {
                    cloned.description = desc.to_owned();
                }
                return Some(cloned);
            }
            RefOr::Ref(r) => {
                if override_description.is_none() && !r.description.is_empty() {
                    override_description = Some(r.description.as_str());
                }
                let raw_name = r.ref_location.strip_prefix("#/components/responses/")?;
                let decoded = decode_json_pointer_token(raw_name);
                current = components
                    .responses
                    .get(decoded.as_ref())
                    .or_else(|| components.responses.get(raw_name))?;
            }
        }
    }
    None
}

pub(crate) fn merge_into_response(
    target: &mut RefOr<Response>,
    incoming: RefOr<Response>,
    components: Option<&crate::Components>,
) {
    if *target == incoming {
        return;
    }
    if matches!(target, RefOr::Ref(_))
        && let Some(components) = components
        && let Some(resolved) = resolve_response_ref(target, components)
    {
        *target = RefOr::Type(resolved);
    }
    let incoming = match incoming {
        RefOr::Ref(_) => match components.and_then(|c| resolve_response_ref(&incoming, c)) {
            Some(resolved) => RefOr::Type(resolved),
            None => incoming,
        },
        other => other,
    };
    if let (RefOr::Type(target_res), RefOr::Type(incoming_res)) = (target, incoming) {
        if target_res.description != incoming_res.description {
            target_res.description = "Response".into();
        }
        for (media_type, incoming_content) in incoming_res.contents {
            if let Some(existing_content) = target_res.contents.get_mut(&media_type) {
                existing_content.schema =
                    merge_content_schemas(existing_content.schema.take(), incoming_content.schema);
            } else {
                target_res.contents.insert(media_type, incoming_content);
            }
        }
        for (name, header) in incoming_res.headers {
            target_res.headers.entry(name).or_insert(header);
        }
        for (name, link) in incoming_res.links {
            target_res.links.entry(name).or_insert(link);
        }
        for (name, ext) in incoming_res.extensions {
            target_res.extensions.entry(name).or_insert(ext);
        }
    }
}

fn merge_response_slot(
    slot: &mut Option<RefOr<Response>>,
    incoming: RefOr<Response>,
    components: Option<&crate::Components>,
) {
    match slot {
        Some(existing) => merge_into_response(existing, incoming, components),
        None => *slot = Some(incoming),
    }
}

fn is_bodyless_status(code: salvo_core::http::StatusCode) -> bool {
    use salvo_core::http::StatusCode;
    code.is_informational()
        || matches!(
            code,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
}

fn template_for_status(
    code: salvo_core::http::StatusCode,
    template: &RefOr<Response>,
    components: Option<&crate::Components>,
) -> RefOr<Response> {
    if !is_bodyless_status(code) {
        return template.clone();
    }
    let mut resolved = match template {
        RefOr::Type(res) => res.clone(),
        RefOr::Ref(_) => match components.and_then(|c| resolve_response_ref(template, c)) {
            Some(res) => res,
            None => return template.clone(),
        },
    };
    resolved.contents.clear();
    RefOr::Type(resolved)
}

/// Collection for save [`Operation`]s.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
pub struct Operations(pub PropMap<PathItemType, Operation>);
impl Deref for Operations {
    type Target = PropMap<PathItemType, Operation>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for Operations {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl IntoIterator for Operations {
    type Item = (PathItemType, Operation);
    type IntoIter = <PropMap<PathItemType, Operation> as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
impl Operations {
    /// Construct a new empty [`Operations`]. This is effectively same as calling
    /// [`Operations::default`].
    #[must_use]
    pub fn new() -> Self {
        Default::default()
    }

    /// Returns `true` if instance contains no elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Add a new operation and returns `self`.
    #[must_use]
    pub fn operation<K: Into<PathItemType>, O: Into<Operation>>(
        mut self,
        item_type: K,
        operation: O,
    ) -> Self {
        self.insert(item_type, operation);
        self
    }

    /// Inserts a key-value pair into the instance.
    pub fn insert<K: Into<PathItemType>, O: Into<Operation>>(
        &mut self,
        item_type: K,
        operation: O,
    ) {
        self.0.insert(item_type.into(), operation.into());
    }

    /// Moves all elements from `other` into `self`, leaving `other` empty.
    ///
    /// If a key from `other` is already present in `self`, the respective
    /// value from `self` will be overwritten with the respective value from `other`.
    pub fn append(&mut self, other: &mut Self) {
        self.0.append(&mut other.0);
    }
    /// Extends a collection with the contents of an iterator.
    pub fn extend<I>(&mut self, iter: I)
    where
        I: IntoIterator<Item = (PathItemType, Operation)>,
    {
        for (item_type, operation) in iter {
            self.insert(item_type, operation);
        }
    }
}

/// Implements [OpenAPI Operation Object][operation] object.
///
/// [operation]: https://spec.openapis.org/oas/latest.html#operation-object
#[non_exhaustive]
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    /// List of tags used for grouping operations.
    ///
    /// When used with derive [`#[salvo_oapi::endpoint(...)]`][derive_path] attribute macro the
    /// default value used will be resolved from handler path provided in
    /// `#[openapi(paths(...))]` with [`#[derive(OpenApi)]`][derive_openapi] macro. If path
    /// resolves to `None` value `crate` will be used by default.
    ///
    /// [derive_path]: ../../attr.path.html
    /// [derive_openapi]: ../../derive.OpenApi.html
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,

    /// Short summary what [`Operation`] does.
    ///
    /// When used with derive [`#[salvo_oapi::endpoint(...)]`][derive_path] attribute macro the
    /// value is taken from **first line** of doc comment.
    ///
    /// [derive_path]: ../../attr.path.html
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,

    /// Long explanation of [`Operation`] behaviour. Markdown syntax is supported.
    ///
    /// When used with derive [`#[salvo_oapi::endpoint(...)]`][derive_path] attribute macro the
    /// doc comment is used as value for description.
    ///
    /// [derive_path]: ../../attr.path.html
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Unique identifier for the API [`Operation`]. Most typically this is mapped to handler
    /// function name.
    ///
    /// When used with derive [`#[salvo_oapi::endpoint(...)]`][derive_path] attribute macro the
    /// handler function name will be used by default.
    ///
    /// [derive_path]: ../../attr.path.html
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,

    #[serde(skip)]
    pub(crate) auto_operation_id: AutoOperationId,

    #[serde(skip)]
    pub(crate) status_tuple_response: StatusTupleResponse,

    /// Additional external documentation for this operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_docs: Option<ExternalDocs>,

    /// List of applicable parameters for this [`Operation`].
    #[serde(default, skip_serializing_if = "Parameters::is_empty")]
    pub parameters: Parameters,

    /// Optional request body for this [`Operation`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_body: Option<RefOr<RequestBody>>,

    /// List of possible responses returned by the [`Operation`].
    pub responses: Responses,

    /// Map of possible out-of-band callbacks related to this [`Operation`].
    ///
    /// The key is a unique identifier for the [`Callback`]; each value describes a set of
    /// requests that may be initiated by the API provider. Callbacks may be inlined or
    /// referenced via [`RefOr::Ref`] when reusable callbacks are defined elsewhere.
    #[serde(skip_serializing_if = "PropMap::is_empty", default)]
    pub callbacks: PropMap<String, RefOr<Callback>>,

    /// Define whether the operation is deprecated or not and thus should be avoided consuming.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<Deprecated>,

    /// Declaration which security mechanisms can be used for the operation. Only one
    /// [`SecurityRequirement`] must be met.
    ///
    /// Security for the [`Operation`] can be set to optional by adding empty security with
    /// [`SecurityRequirement::default`].
    ///
    /// `None` inherits the document's security policy. `Some(Vec::new())` serializes as
    /// `security: []` and removes that policy for this operation. Direct field users should
    /// wrap an explicit list in `Some`; the [`Operation::securities`] builder accepts the
    /// list directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "security")]
    pub securities: Option<Vec<SecurityRequirement>>,

    /// Alternative [`Server`]s for this [`Operation`].
    #[serde(default, skip_serializing_if = "Servers::is_empty")]
    pub servers: Servers,

    /// Optional extensions "x-something"
    #[serde(skip_serializing_if = "PropMap::is_empty", flatten)]
    pub extensions: PropMap<String, serde_json::Value>,
}

impl Operation {
    /// Construct a new API [`Operation`].
    #[must_use]
    pub fn new() -> Self {
        Default::default()
    }

    /// Add or change tags of the [`Operation`].
    #[must_use]
    pub fn tags<I, T>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        self.tags = tags.into_iter().map(|t| t.into()).collect();
        self
    }
    /// Append tag to [`Operation`] tags and returns `Self`.
    #[must_use]
    pub fn add_tag<S: Into<String>>(mut self, tag: S) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Add or change short summary of the [`Operation`].
    #[must_use]
    pub fn summary<S: Into<String>>(mut self, summary: S) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// Add or change description of the [`Operation`].
    #[must_use]
    pub fn description<S: Into<String>>(mut self, description: S) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Add or change operation id of the [`Operation`].
    #[must_use]
    pub fn operation_id<S: Into<String>>(mut self, operation_id: S) -> Self {
        self.operation_id = Some(operation_id.into());
        self.auto_operation_id = AutoOperationId::default();
        self
    }

    /// Record an inferred ID for disambiguation when attaching an endpoint to routes.
    #[doc(hidden)]
    pub fn assign_auto_operation_id(&mut self, operation_id: String) {
        self.operation_id = Some(operation_id.clone());
        self.auto_operation_id = AutoOperationId(Some((operation_id.clone(), operation_id)));
    }

    pub(crate) fn auto_operation_id_base(&self) -> Option<&str> {
        self.auto_operation_id
            .0
            .as_ref()
            .filter(|(_, current)| self.operation_id.as_ref() == Some(current))
            .map(|(base, _)| base.as_str())
    }

    pub(crate) fn update_auto_operation_id(&mut self, operation_id: String) {
        if let Some((_, current)) = &mut self.auto_operation_id.0 {
            current.clone_from(&operation_id);
        }
        self.operation_id = Some(operation_id);
    }

    pub(crate) fn record_tuple_response(
        &mut self,
        components: &crate::Components,
        response: RefOr<Response>,
    ) {
        merge_response_slot(
            &mut self.status_tuple_response.tuple,
            response.clone(),
            Some(components),
        );
        self.merge_auto_default_response(response, Some(components));
    }

    #[cfg(feature = "rfc9457")]
    pub(crate) fn record_problem_response(
        &mut self,
        components: &crate::Components,
        response: RefOr<Response>,
    ) {
        merge_response_slot(
            &mut self.status_tuple_response.problem,
            response.clone(),
            Some(components),
        );
        self.merge_auto_default_response(response, Some(components));
    }

    pub(crate) fn record_redirect_response(
        &mut self,
        components: &crate::Components,
        response: RefOr<Response>,
    ) {
        merge_response_slot(
            &mut self.status_tuple_response.redirect,
            response,
            Some(components),
        );
    }

    fn merge_auto_default_response(
        &mut self,
        response: RefOr<Response>,
        components: Option<&crate::Components>,
    ) {
        let can_track_auto = match (
            self.responses.get("default"),
            &self.status_tuple_response.auto_default,
        ) {
            (None, _) => true,
            (Some(current), Some(prev)) => current == prev,
            (Some(_), None) => false,
        };
        match self.responses.get_mut("default") {
            Some(existing) => merge_into_response(existing, response, components),
            None => {
                self.responses.insert("default", response);
            }
        }
        if can_track_auto {
            self.status_tuple_response.auto_default = self.responses.get("default").cloned();
        }
    }

    #[doc(hidden)]
    pub fn merge_response<R: Into<RefOr<Response>>>(
        &mut self,
        components: &crate::Components,
        code: &str,
        response: R,
    ) {
        let response = response.into();
        match self.responses.get_mut(code) {
            Some(existing) => merge_into_response(existing, response, Some(components)),
            None => {
                self.responses.insert(code, response);
            }
        }
    }

    #[doc(hidden)]
    pub fn merge_responses(&mut self, components: &crate::Components, responses: Responses) {
        for (code, response) in responses {
            self.merge_response(components, &code, response);
        }
    }

    #[doc(hidden)]
    pub fn finalize_responses_with_components(
        &mut self,
        components: &crate::Components,
        status_codes: &[salvo_core::http::StatusCode],
    ) {
        if status_codes.is_empty() {
            self.finalize_status_templates_inner(Some(components));
        } else {
            self.retain_status_codes_inner(Some(components), status_codes);
        }
    }

    #[doc(hidden)]
    pub fn retain_status_codes(&mut self, status_codes: &[salvo_core::http::StatusCode]) {
        self.retain_status_codes_inner(None, status_codes);
    }

    fn retain_status_codes_inner(
        &mut self,
        components: Option<&crate::Components>,
        status_codes: &[salvo_core::http::StatusCode],
    ) {
        if status_codes.is_empty() {
            return;
        }
        let default_is_auto = self.status_tuple_response.auto_default.is_some()
            && self.responses.get("default") == self.status_tuple_response.auto_default.as_ref();

        self.responses.retain(|k, _| {
            if let Ok(code) = k.parse::<salvo_core::http::StatusCode>() {
                status_codes.contains(&code)
            } else {
                true
            }
        });

        let tuple_template = self.status_tuple_response.tuple.take();
        let problem_template = self.status_tuple_response.problem.take();
        let redirect_template = self.status_tuple_response.redirect.take();
        let explicit_codes = std::mem::take(&mut self.status_tuple_response.explicit_codes);
        self.status_tuple_response.auto_default = None;

        if tuple_template.is_some() || problem_template.is_some() || redirect_template.is_some() {
            let mut tuple_materialized = false;
            let mut problem_materialized = false;
            for code in status_codes {
                let is_err = code.is_client_error() || code.is_server_error();
                let is_redir = code.is_redirection();
                if let Some(existing) = self.responses.get_mut(code.as_str()) {
                    if explicit_codes.contains(code.as_str()) {
                        tuple_materialized = true;
                        if is_err {
                            problem_materialized = true;
                        }
                        continue;
                    }
                    if let Some(template) = &tuple_template {
                        merge_into_response(
                            existing,
                            template_for_status(*code, template, components),
                            components,
                        );
                        tuple_materialized = true;
                    }
                    if is_redir && let Some(redir) = &redirect_template {
                        merge_into_response(
                            existing,
                            template_for_status(*code, redir, components),
                            components,
                        );
                    }
                    if is_err && let Some(prob) = &problem_template {
                        merge_into_response(
                            existing,
                            template_for_status(*code, prob, components),
                            components,
                        );
                        problem_materialized = true;
                    }
                    continue;
                }
                let mut entry: Option<RefOr<Response>> = None;
                if let Some(template) = &tuple_template {
                    merge_response_slot(
                        &mut entry,
                        template_for_status(*code, template, components),
                        components,
                    );
                    tuple_materialized = true;
                }
                if is_redir && let Some(redir) = &redirect_template {
                    merge_response_slot(
                        &mut entry,
                        template_for_status(*code, redir, components),
                        components,
                    );
                }
                if is_err && let Some(prob) = &problem_template {
                    merge_response_slot(
                        &mut entry,
                        template_for_status(*code, prob, components),
                        components,
                    );
                    problem_materialized = true;
                }
                if let Some(mut entry) = entry {
                    if let RefOr::Type(res) = &mut entry
                        && matches!(res.description.as_str(), "Response" | "Redirect")
                        && let Some(reason) = code.canonical_reason()
                    {
                        res.description = reason.into();
                    }
                    self.responses.insert(code.as_str(), entry);
                }
            }
            if default_is_auto {
                let keep_tuple = tuple_template.filter(|_| !tuple_materialized);
                let keep_problem = problem_template.filter(|_| !problem_materialized);
                let mut remaining: Option<RefOr<Response>> = None;
                if let Some(t) = keep_tuple {
                    merge_response_slot(&mut remaining, t, components);
                }
                if let Some(p) = keep_problem {
                    merge_response_slot(&mut remaining, p, components);
                }
                match remaining {
                    Some(rem) => {
                        self.responses.insert("default", rem);
                    }
                    None => {
                        self.responses.remove("default");
                    }
                }
            }
        }
    }

    #[doc(hidden)]
    pub fn finalize_status_templates(&mut self) {
        self.finalize_status_templates_inner(None);
    }

    fn finalize_status_templates_inner(&mut self, components: Option<&crate::Components>) {
        let tuple_template = self.status_tuple_response.tuple.take();
        let problem_template = self.status_tuple_response.problem.take();
        let redirect_template = self.status_tuple_response.redirect.take();
        let explicit_codes = std::mem::take(&mut self.status_tuple_response.explicit_codes);
        self.status_tuple_response.auto_default = None;

        if tuple_template.is_none() && problem_template.is_none() && redirect_template.is_none() {
            return;
        }

        let keys: Vec<String> = self.responses.keys().cloned().collect();
        for key in keys {
            if key == "default" || explicit_codes.contains(&key) {
                continue;
            }
            let Ok(code) = key.parse::<salvo_core::http::StatusCode>() else {
                continue;
            };
            let is_err = code.is_client_error() || code.is_server_error();
            let is_redir = code.is_redirection();
            if let Some(existing) = self.responses.get_mut(&key) {
                if let Some(template) = &tuple_template {
                    merge_into_response(
                        existing,
                        template_for_status(code, template, components),
                        components,
                    );
                }
                if is_redir && let Some(redir) = &redirect_template {
                    merge_into_response(
                        existing,
                        template_for_status(code, redir, components),
                        components,
                    );
                }
                if is_err && let Some(prob) = &problem_template {
                    merge_into_response(
                        existing,
                        template_for_status(code, prob, components),
                        components,
                    );
                }
            }
        }
    }

    #[doc(hidden)]
    pub fn insert_explicit_response<S: Into<String>, R: Into<RefOr<Response>>>(
        &mut self,
        code: S,
        response: R,
    ) {
        let code = code.into();
        self.status_tuple_response
            .explicit_codes
            .insert(code.clone());
        self.responses.insert(code, response);
    }

    #[doc(hidden)]
    pub fn append_explicit_responses(&mut self, mut responses: Responses) {
        for code in responses.keys() {
            self.status_tuple_response
                .explicit_codes
                .insert(code.clone());
        }
        self.responses.append(&mut responses);
    }

    /// Add or change parameters of the [`Operation`].
    #[must_use]
    pub fn parameters<I: IntoIterator<Item = P>, P: Into<RefOr<Parameter>>>(
        mut self,
        parameters: I,
    ) -> Self {
        self.parameters.extend(parameters);
        self
    }
    /// Append parameter to [`Operation`] parameters and returns `Self`.
    #[must_use]
    pub fn add_parameter<P: Into<RefOr<Parameter>>>(mut self, parameter: P) -> Self {
        self.parameters.insert(parameter);
        self
    }

    /// Add or change request body of the [`Operation`].
    #[must_use]
    pub fn request_body(mut self, request_body: impl Into<RefOr<RequestBody>>) -> Self {
        self.request_body = Some(request_body.into());
        self
    }

    /// Add or change responses of the [`Operation`].
    #[must_use]
    pub fn responses<R: Into<Responses>>(mut self, responses: R) -> Self {
        self.responses = responses.into();
        self
    }
    /// Append status code and a [`Response`] to the [`Operation`] responses map and returns `Self`.
    ///
    /// * `code` must be valid HTTP status code.
    /// * `response` is instances of [`Response`].
    #[must_use]
    pub fn add_response<S: Into<String>, R: Into<RefOr<Response>>>(
        mut self,
        code: S,
        response: R,
    ) -> Self {
        self.responses.insert(code, response);
        self
    }

    /// Add or change deprecated status of the [`Operation`].
    #[must_use]
    pub fn deprecated<D: Into<Deprecated>>(mut self, deprecated: D) -> Self {
        self.deprecated = Some(deprecated.into());
        self
    }

    /// Add or change list of [`SecurityRequirement`]s that are available for [`Operation`].
    /// An empty list explicitly removes the document's security policy for this operation.
    #[must_use]
    pub fn securities<I: IntoIterator<Item = SecurityRequirement>>(
        mut self,
        securities: I,
    ) -> Self {
        self.securities = Some(securities.into_iter().collect());
        self
    }
    /// Append [`SecurityRequirement`] to [`Operation`] security requirements and returns `Self`.
    #[must_use]
    pub fn add_security(mut self, security: SecurityRequirement) -> Self {
        self.securities.get_or_insert_default().push(security);
        self
    }

    /// Add or change list of [`Server`]s of the [`Operation`].
    #[must_use]
    pub fn servers<I: IntoIterator<Item = Server>>(mut self, servers: I) -> Self {
        self.servers = Servers(servers.into_iter().collect());
        self
    }
    /// Append a new [`Server`] to the [`Operation`] servers and returns `Self`.
    #[must_use]
    pub fn add_server(mut self, server: Server) -> Self {
        self.servers.insert(server);
        self
    }

    /// Replace the [`Operation`]'s callbacks map and return `Self`.
    #[must_use]
    pub fn callbacks<I, K, V>(mut self, callbacks: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<RefOr<Callback>>,
    {
        self.callbacks = callbacks
            .into_iter()
            .map(|(name, callback)| (name.into(), callback.into()))
            .collect();
        self
    }

    /// Append a single named [`Callback`] to the [`Operation`] callbacks map and return `Self`.
    #[must_use]
    pub fn add_callback<K: Into<String>, V: Into<RefOr<Callback>>>(
        mut self,
        name: K,
        callback: V,
    ) -> Self {
        self.callbacks.insert(name.into(), callback.into());
        self
    }

    /// For easy chaining of operations.
    #[must_use]
    pub fn then<F>(self, func: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        func(self)
    }
}

#[cfg(test)]
mod tests {
    use assert_json_diff::assert_json_eq;
    use serde_json::json;

    use super::{Operation, Operations};
    use crate::security::SecurityRequirement;
    use crate::server::Server;
    use crate::{
        Callback, Deprecated, Parameter, PathItem, PathItemType, RefOr, RequestBody, Responses,
    };

    #[test]
    fn operation_new() {
        let operation = Operation::new();

        assert!(operation.tags.is_empty());
        assert!(operation.summary.is_none());
        assert!(operation.description.is_none());
        assert!(operation.operation_id.is_none());
        assert!(operation.external_docs.is_none());
        assert!(operation.parameters.is_empty());
        assert!(operation.request_body.is_none());
        assert!(operation.responses.is_empty());
        assert!(operation.callbacks.is_empty());
        assert!(operation.deprecated.is_none());
        assert!(operation.securities.is_none());
        assert!(operation.servers.is_empty());
    }

    #[test]
    fn test_build_operation() {
        let operation = Operation::new()
            .tags(["tag1", "tag2"])
            .add_tag("tag3")
            .summary("summary")
            .description("description")
            .operation_id("operation_id")
            .parameters([Parameter::new("param1")])
            .add_parameter(Parameter::new("param2"))
            .request_body(RequestBody::new())
            .responses(Responses::new())
            .deprecated(Deprecated::False)
            .securities([SecurityRequirement::new("api_key", ["read:items"])])
            .servers([Server::new("/api")]);

        assert_json_eq!(
            operation,
            json!({
                "responses": {},
                "parameters": [
                    {
                        "name": "param1",
                        "in": "path",
                        "required": true
                    },
                    {
                        "name": "param2",
                        "in": "path",
                        "required": true
                    }
                ],
                "operationId": "operation_id",
                "deprecated": false,
                "security": [
                    {
                        "api_key": ["read:items"]
                    }
                ],
                "servers": [{"url": "/api"}],
                "summary": "summary",
                "tags": ["tag1", "tag2", "tag3"],
                "description": "description",
                "requestBody": {
                    "content": {}
                }
            })
        );
    }

    #[test]
    fn operation_security() {
        let security_requirement1 =
            SecurityRequirement::new("api_oauth2_flow", ["edit:items", "read:items"]);
        let security_requirement2 = SecurityRequirement::new("api_oauth2_flow", ["remove:items"]);
        let operation = Operation::new()
            .add_security(security_requirement1)
            .add_security(security_requirement2);

        assert_eq!(operation.securities.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn operation_server() {
        let server1 = Server::new("/api");
        let server2 = Server::new("/admin");
        let operation = Operation::new().add_server(server1).add_server(server2);
        assert!(!operation.servers.is_empty());
    }

    #[test]
    fn test_operations() {
        let operations = Operations::new();
        assert!(operations.is_empty());

        let mut operations = operations.operation(PathItemType::Get, Operation::new());
        operations.insert(PathItemType::Post, Operation::new());
        operations.extend([(PathItemType::Head, Operation::new())]);
        assert_eq!(3, operations.len());
    }

    #[test]
    fn test_operations_into_iter() {
        let mut operations = Operations::new();
        operations.insert(PathItemType::Get, Operation::new());
        operations.insert(PathItemType::Post, Operation::new());
        operations.insert(PathItemType::Head, Operation::new());

        let mut iter = operations.into_iter();
        assert_eq!((PathItemType::Get, Operation::new()), iter.next().unwrap());
        assert_eq!((PathItemType::Post, Operation::new()), iter.next().unwrap());
        assert_eq!((PathItemType::Head, Operation::new()), iter.next().unwrap());
    }

    #[test]
    fn operation_callbacks_serialize_as_per_spec() {
        let callback = Callback::new().path(
            "{$request.body#/callbackUrl}",
            PathItem::new(PathItemType::Post, Operation::new()),
        );
        let operation = Operation::new()
            .add_callback("orderShipped", callback)
            .add_callback(
                "orderRefunded",
                RefOr::Ref(crate::Ref::new("#/components/callbacks/RefundEvent")),
            );

        assert_json_eq!(
            operation,
            json!({
                "responses": {},
                "callbacks": {
                    "orderShipped": {
                        "{$request.body#/callbackUrl}": {
                            "post": { "responses": {} }
                        }
                    },
                    "orderRefunded": {
                        "$ref": "#/components/callbacks/RefundEvent"
                    }
                }
            })
        );
    }

    #[test]
    fn test_operations_then() {
        let print_operation = |operation: Operation| {
            println!("{operation:?}");
            operation
        };
        let operation = Operation::new();

        let _ = operation.then(print_operation);
    }
}
