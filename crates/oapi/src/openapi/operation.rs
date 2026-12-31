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
    pub(crate) untracked_default: Option<RefOr<Response>>,
    pub(crate) auto_default: Option<RefOr<Response>>,
    pub(crate) explicit_codes: std::collections::HashSet<String>,
}
impl PartialEq for StatusTupleResponse {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// Nonserialized marker indicating an endpoint opted out of OpenAPI generation via
/// `#[endpoint(skip)]`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SkippedFlag(pub(crate) bool);
impl PartialEq for SkippedFlag {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PendingExtractionIssue {
    pub(crate) field: String,
    pub(crate) reason: String,
    pub(crate) parameter_names: Vec<String>,
    pub(crate) touches_body: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ConditionalPathParam {
    pub(crate) candidates: Vec<String>,
    pub(crate) parameter: Parameter,
    pub(crate) must_materialize: bool,
}

/// Nonserialized extraction diagnostics and conditional path parameters recorded during
/// `EndpointArgRegister::register` and finalized against explicit `#[endpoint(...)]` overrides
/// and the matched route template.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExtractionTracker {
    pub(crate) issues: Vec<PendingExtractionIssue>,
    pub(crate) conditional_path_params: Vec<ConditionalPathParam>,
    pub(crate) explicit_parameters: std::collections::HashSet<String>,
    pub(crate) explicit_request_body: bool,
}
impl PartialEq for ExtractionTracker {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

fn is_plain_any_of(any_of: &AnyOf) -> bool {
    any_of.schema_type.is_any_value()
        && any_of.title.is_none()
        && any_of.description.is_none()
        && any_of.default_value.is_none()
        && any_of.examples.is_empty()
        && any_of.discriminator.is_none()
        && any_of.extensions.is_empty()
}

fn push_unique_schema(items: &mut Vec<RefOr<Schema>>, candidate: RefOr<Schema>) {
    match candidate {
        RefOr::Type(Schema::AnyOf(any_of)) if is_plain_any_of(&any_of) => {
            for item in any_of.items {
                if !items.contains(&item) {
                    items.push(item);
                }
            }
        }
        other => {
            if !items.contains(&other) {
                items.push(other);
            }
        }
    }
}

fn merge_content_schemas(
    left: Option<RefOr<Schema>>,
    right: Option<RefOr<Schema>>,
) -> Option<RefOr<Schema>> {
    let (Some(left), Some(right)) = (left, right) else {
        // An absent `schema` on a Media Type Object leaves that media type unconstrained;
        // narrowing it to the other branch's schema would reject valid responses.
        return None;
    };
    if left == right {
        return Some(left);
    }
    let mut items = Vec::new();
    push_unique_schema(&mut items, left);
    push_unique_schema(&mut items, right);
    if items.len() == 1 {
        items.pop()
    } else {
        let mut any_of = AnyOf::new();
        any_of.items = items;
        Some(RefOr::Type(Schema::AnyOf(any_of)))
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

fn resolve_content_ref(
    entry: &crate::Content,
    components: Option<&crate::Components>,
) -> crate::Content {
    let mut current = entry;
    for _ in 0..16 {
        let Some(ref_loc) = current.ref_location.as_deref() else {
            return current.clone();
        };
        let Some(components) = components else {
            return current.clone();
        };
        let Some(raw_name) = ref_loc.strip_prefix("#/components/mediaTypes/") else {
            return current.clone();
        };
        let decoded = decode_json_pointer_token(raw_name);
        let Some(RefOr::Type(next)) = components
            .media_types
            .get(decoded.as_ref())
            .or_else(|| components.media_types.get(raw_name))
        else {
            return current.clone();
        };
        current = next;
    }
    current.clone()
}

fn merge_contents(
    left: &crate::Content,
    right: &crate::Content,
    components: Option<&crate::Components>,
) -> crate::Content {
    if left == right {
        return left.clone();
    }
    let mut target = resolve_content_ref(left, components);
    let incoming = resolve_content_ref(right, components);
    if target == incoming {
        return target;
    }
    target.ref_location = None;
    target.schema = merge_content_schemas(target.schema.take(), incoming.schema);
    if target.item_schema.is_some() || incoming.item_schema.is_some() {
        target.item_schema = merge_content_schemas(target.item_schema.take(), incoming.item_schema);
    }
    for (name, example) in incoming.examples {
        target.examples.entry(name).or_insert(example);
    }
    if !target.examples.is_empty() {
        target.example = None;
    } else if target.example.is_none() {
        target.example = incoming.example;
    }
    for (name, ext) in incoming.extensions {
        target.extensions.entry(name).or_insert(ext);
    }
    target
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedMediaType {
    type_: String,
    subtype: String,
    params: Vec<(String, String)>,
}

fn parse_media_type(raw: &str) -> Option<ParsedMediaType> {
    let (essence, rest) = match raw.split_once(';') {
        Some((e, r)) => (e.trim(), r),
        None => (raw.trim(), ""),
    };
    let (t, s) = essence.split_once('/')?;
    let type_ = t.trim().to_ascii_lowercase();
    let subtype = s.trim().to_ascii_lowercase();
    if type_.is_empty() || subtype.is_empty() {
        return None;
    }

    let mut params = Vec::new();
    let bytes = rest.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        while idx < bytes.len() && (bytes[idx].is_ascii_whitespace() || bytes[idx] == b';') {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let name_start = idx;
        while idx < bytes.len() && bytes[idx] != b'=' && bytes[idx] != b';' {
            idx += 1;
        }
        let name = rest[name_start..idx].trim().to_ascii_lowercase();
        if idx >= bytes.len() || bytes[idx] != b'=' {
            continue;
        }
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        let val = if idx < bytes.len() && bytes[idx] == b'"' {
            idx += 1;
            let mut unescaped = String::new();
            while idx < bytes.len() {
                let ch = rest[idx..].chars().next().expect("idx < len");
                idx += ch.len_utf8();
                if ch == '"' {
                    break;
                }
                if ch == '\\' && idx < bytes.len() {
                    let escaped = rest[idx..].chars().next().expect("idx < len");
                    idx += escaped.len_utf8();
                    unescaped.push(escaped);
                } else {
                    unescaped.push(ch);
                }
            }
            while idx < bytes.len() && bytes[idx] != b';' {
                idx += 1;
            }
            unescaped
        } else {
            let val_start = idx;
            while idx < bytes.len() && bytes[idx] != b';' {
                idx += 1;
            }
            rest[val_start..idx].trim().to_owned()
        };
        if !name.is_empty() {
            let norm_val = if name == "charset" {
                val.to_ascii_lowercase()
            } else {
                val
            };
            params.push((name, norm_val));
        }
    }
    params.sort();
    params.dedup();
    Some(ParsedMediaType {
        type_,
        subtype,
        params,
    })
}

fn same_media_type(left: &str, right: &str) -> bool {
    match (parse_media_type(left), parse_media_type(right)) {
        (Some(l), Some(r)) => l == r,
        _ => left.trim().eq_ignore_ascii_case(right.trim()),
    }
}

fn media_type_specificity(
    candidate: &ParsedMediaType,
    target: &ParsedMediaType,
) -> Option<(u8, usize)> {
    let tier = if candidate.type_ == target.type_ && candidate.subtype == target.subtype {
        3
    } else if candidate.type_ == target.type_ && candidate.subtype == "*" && target.subtype != "*" {
        2
    } else if candidate.type_ == "*"
        && candidate.subtype == "*"
        && !(target.type_ == "*" && target.subtype == "*")
    {
        1
    } else {
        return None;
    };
    if !candidate
        .params
        .iter()
        .all(|param| target.params.binary_search(param).is_ok())
    {
        return None;
    }
    Some((tier, candidate.params.len()))
}

fn effective_content_for_media_type(
    contents: &indexmap::IndexMap<String, crate::Content>,
    media_type: &str,
    components: Option<&crate::Components>,
) -> Option<crate::Content> {
    let Some(target) = parse_media_type(media_type) else {
        return contents
            .get(media_type)
            .or_else(|| {
                contents
                    .iter()
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case(media_type.trim()))
                    .map(|(_, v)| v)
            })
            .cloned();
    };
    let mut best_rank: Option<(u8, usize)> = None;
    let mut best_matches: Vec<&crate::Content> = Vec::new();
    for (cand_key, cand_content) in contents {
        let Some(cand) = parse_media_type(cand_key) else {
            continue;
        };
        let Some(rank) = media_type_specificity(&cand, &target) else {
            continue;
        };
        match best_rank {
            None => {
                best_rank = Some(rank);
                best_matches.push(cand_content);
            }
            Some(curr) if rank > curr => {
                best_rank = Some(rank);
                best_matches.clear();
                best_matches.push(cand_content);
            }
            Some(curr) if rank == curr => {
                best_matches.push(cand_content);
            }
            Some(_) => {}
        }
    }
    let mut iter = best_matches.into_iter();
    let first = iter.next()?.clone();
    Some(iter.fold(first, |acc, next| merge_contents(&acc, next, components)))
}

fn merge_content_maps(
    left: &indexmap::IndexMap<String, crate::Content>,
    right: &indexmap::IndexMap<String, crate::Content>,
    components: Option<&crate::Components>,
) -> indexmap::IndexMap<String, crate::Content> {
    let mut keys: Vec<String> = left.keys().cloned().collect();
    for key in right.keys() {
        if !keys.iter().any(|existing| same_media_type(existing, key)) {
            keys.push(key.clone());
        }
    }
    let mut merged = indexmap::IndexMap::new();
    for key in keys {
        let left_eff = effective_content_for_media_type(left, &key, components);
        let right_eff = effective_content_for_media_type(right, &key, components);
        let content = match (left_eff, right_eff) {
            (Some(l), Some(r)) => merge_contents(&l, &r, components),
            (Some(only), None) | (None, Some(only)) => only,
            (None, None) => continue,
        };
        merged.insert(key, content);
    }
    merged
}

fn make_header_optional(mut hdr: crate::Header) -> crate::Header {
    if hdr.required == Some(true) {
        hdr.required = None;
    }
    hdr
}

fn collapse_header_content(
    content_map: &PropMap<String, crate::Content>,
    components: Option<&crate::Components>,
) -> Option<(String, crate::Content)> {
    let mut iter = content_map.iter();
    let (first_mt, first_c) = iter.next()?;
    let mut merged_mt = first_mt.clone();
    let mut merged_c = first_c.clone();
    for (next_mt, next_c) in iter {
        merged_mt = common_header_media_type(&merged_mt, next_mt);
        merged_c = merge_contents(&merged_c, next_c, components);
    }
    Some((merged_mt, merged_c))
}

fn common_header_media_type(left: &str, right: &str) -> String {
    if same_media_type(left, right) {
        return left.to_owned();
    }
    if let (Some(l), Some(r)) = (parse_media_type(left), parse_media_type(right)) {
        if l.type_ == r.type_ && l.subtype == r.subtype {
            return format!("{}/{}", l.type_, l.subtype);
        }
        if l.type_ == r.type_ && l.type_ != "*" {
            return format!("{}/*", l.type_);
        }
    }
    "*/*".to_owned()
}

fn header_schema_as_content(hdr: &crate::Header) -> crate::Content {
    let mut content = crate::Content {
        schema: hdr.schema.clone(),
        example: hdr.example.clone(),
        examples: hdr.examples.clone(),
        ..Default::default()
    };
    if !content.examples.is_empty() {
        content.example = None;
    }
    content
}

fn merge_headers(
    left_hdr: &crate::Header,
    right_hdr: &crate::Header,
    components: Option<&crate::Components>,
) -> crate::Header {
    if left_hdr == right_hdr {
        return left_hdr.clone();
    }
    let mut l = left_hdr.clone();
    l.required = if l.required == Some(true) && right_hdr.required == Some(true) {
        Some(true)
    } else {
        None
    };
    if l.description.is_none() {
        l.description.clone_from(&right_hdr.description);
    }
    if l.deprecated != right_hdr.deprecated {
        l.deprecated = None;
    }
    for (ext_k, ext_v) in &right_hdr.extensions {
        l.extensions
            .entry(ext_k.clone())
            .or_insert_with(|| ext_v.clone());
    }

    match (
        collapse_header_content(&left_hdr.content, components),
        collapse_header_content(&right_hdr.content, components),
    ) {
        (None, None) => {
            l.schema = merge_content_schemas(l.schema.take(), right_hdr.schema.clone())
                .or_else(|| Some(RefOr::Type(Schema::Object(Box::new(crate::Object::new())))));
            for (name, example) in &right_hdr.examples {
                l.examples
                    .entry(name.clone())
                    .or_insert_with(|| example.clone());
            }
            if !l.examples.is_empty() {
                l.example = None;
            } else if l.example.is_none() {
                l.example.clone_from(&right_hdr.example);
            }
        }
        (Some((l_mt, l_c)), Some((r_mt, r_c))) => {
            let mt = common_header_media_type(&l_mt, &r_mt);
            let merged_c = merge_contents(&l_c, &r_c, components);
            l.schema = None;
            l.style = None;
            l.explode = None;
            l.example = None;
            l.examples.clear();
            l.content.clear();
            l.content.insert(mt, merged_c);
        }
        (Some((c_mt, c_val)), None) => {
            let rhs_c = header_schema_as_content(right_hdr);
            let mt = common_header_media_type(&c_mt, "text/plain");
            let merged_c = merge_contents(&c_val, &rhs_c, components);
            l.schema = None;
            l.style = None;
            l.explode = None;
            l.example = None;
            l.examples.clear();
            l.content.clear();
            l.content.insert(mt, merged_c);
        }
        (None, Some((c_mt, c_val))) => {
            let lhs_c = header_schema_as_content(left_hdr);
            let mt = common_header_media_type("text/plain", &c_mt);
            let merged_c = merge_contents(&lhs_c, &c_val, components);
            l.schema = None;
            l.style = None;
            l.explode = None;
            l.example = None;
            l.examples.clear();
            l.content.clear();
            l.content.insert(mt, merged_c);
        }
    }
    l
}

fn merge_header_maps(
    left: &PropMap<String, crate::Header>,
    right: &PropMap<String, crate::Header>,
    components: Option<&crate::Components>,
) -> PropMap<String, crate::Header> {
    let mut merged = PropMap::new();
    for (name, left_hdr) in left {
        if let Some((_, right_hdr)) = right.iter().find(|(rk, _)| rk.eq_ignore_ascii_case(name)) {
            merged.insert(name.clone(), merge_headers(left_hdr, right_hdr, components));
        } else {
            merged.insert(name.clone(), make_header_optional(left_hdr.clone()));
        }
    }
    for (name, right_hdr) in right {
        if !merged.keys().any(|k| k.eq_ignore_ascii_case(name)) {
            merged.insert(name.clone(), make_header_optional(right_hdr.clone()));
        }
    }
    merged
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
        if *target_res == incoming_res {
            return;
        }
        if target_res.description != incoming_res.description {
            target_res.description = "Response".into();
        }
        target_res.contents =
            merge_content_maps(&target_res.contents, &incoming_res.contents, components);
        target_res.headers =
            merge_header_maps(&target_res.headers, &incoming_res.headers, components);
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

fn status_error_brief(code: salvo_core::http::StatusCode) -> Option<String> {
    use salvo_core::http::{StatusCode, StatusError};
    match code {
        StatusCode::BAD_REQUEST => Some(StatusError::bad_request().brief),
        StatusCode::UNAUTHORIZED => Some(StatusError::unauthorized().brief),
        StatusCode::PAYMENT_REQUIRED => Some(StatusError::payment_required().brief),
        StatusCode::FORBIDDEN => Some(StatusError::forbidden().brief),
        StatusCode::NOT_FOUND => Some(StatusError::not_found().brief),
        StatusCode::METHOD_NOT_ALLOWED => Some(StatusError::method_not_allowed().brief),
        StatusCode::NOT_ACCEPTABLE => Some(StatusError::not_acceptable().brief),
        StatusCode::PROXY_AUTHENTICATION_REQUIRED => {
            Some(StatusError::proxy_authentication_required().brief)
        }
        StatusCode::REQUEST_TIMEOUT => Some(StatusError::request_timeout().brief),
        StatusCode::CONFLICT => Some(StatusError::conflict().brief),
        StatusCode::GONE => Some(StatusError::gone().brief),
        StatusCode::LENGTH_REQUIRED => Some(StatusError::length_required().brief),
        StatusCode::PRECONDITION_FAILED => Some(StatusError::precondition_failed().brief),
        StatusCode::PAYLOAD_TOO_LARGE => Some(StatusError::payload_too_large().brief),
        StatusCode::URI_TOO_LONG => Some(StatusError::uri_too_long().brief),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => Some(StatusError::unsupported_media_type().brief),
        StatusCode::RANGE_NOT_SATISFIABLE => Some(StatusError::range_not_satisfiable().brief),
        StatusCode::EXPECTATION_FAILED => Some(StatusError::expectation_failed().brief),
        StatusCode::IM_A_TEAPOT => Some(StatusError::im_a_teapot().brief),
        StatusCode::MISDIRECTED_REQUEST => Some(StatusError::misdirected_request().brief),
        StatusCode::UNPROCESSABLE_ENTITY => Some(StatusError::unprocessable_entity().brief),
        StatusCode::LOCKED => Some(StatusError::locked().brief),
        StatusCode::FAILED_DEPENDENCY => Some(StatusError::failed_dependency().brief),
        StatusCode::UPGRADE_REQUIRED => Some(StatusError::upgrade_required().brief),
        StatusCode::PRECONDITION_REQUIRED => Some(StatusError::precondition_required().brief),
        StatusCode::TOO_MANY_REQUESTS => Some(StatusError::too_many_requests().brief),
        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE => {
            Some(StatusError::request_header_fields_too_large().brief)
        }
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => {
            Some(StatusError::unavailable_for_legal_reasons().brief)
        }
        StatusCode::INTERNAL_SERVER_ERROR => Some(StatusError::internal_server_error().brief),
        StatusCode::NOT_IMPLEMENTED => Some(StatusError::not_implemented().brief),
        StatusCode::BAD_GATEWAY => Some(StatusError::bad_gateway().brief),
        StatusCode::SERVICE_UNAVAILABLE => Some(StatusError::service_unavailable().brief),
        StatusCode::GATEWAY_TIMEOUT => Some(StatusError::gateway_timeout().brief),
        StatusCode::HTTP_VERSION_NOT_SUPPORTED => {
            Some(StatusError::http_version_not_supported().brief)
        }
        StatusCode::VARIANT_ALSO_NEGOTIATES => Some(StatusError::variant_also_negotiates().brief),
        StatusCode::INSUFFICIENT_STORAGE => Some(StatusError::insufficient_storage().brief),
        StatusCode::LOOP_DETECTED => Some(StatusError::loop_detected().brief),
        StatusCode::NOT_EXTENDED => Some(StatusError::not_extended().brief),
        StatusCode::NETWORK_AUTHENTICATION_REQUIRED => {
            Some(StatusError::network_authentication_required().brief)
        }
        _ => None,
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

    #[serde(skip)]
    pub(crate) oapi_skip: SkippedFlag,

    #[serde(skip)]
    pub(crate) extraction_tracker: ExtractionTracker,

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
    #[serde(
        skip_serializing_if = "PropMap::is_empty",
        serialize_with = "crate::openapi::map::serialize_json_map",
        flatten
    )]
    pub extensions: PropMap<String, serde_json::Value>,
}

impl Operation {
    /// Construct a new API [`Operation`].
    #[must_use]
    pub fn new() -> Self {
        Default::default()
    }

    /// Construct a sentinel skipped [`Operation`] used by `#[endpoint(skip)]`.
    #[doc(hidden)]
    #[must_use]
    pub fn skipped() -> Self {
        Self {
            oapi_skip: SkippedFlag(true),
            ..Default::default()
        }
    }

    #[inline]
    pub(crate) const fn is_oapi_skipped(&self) -> bool {
        self.oapi_skip.0
    }

    #[doc(hidden)]
    pub fn record_extraction_issue(
        &mut self,
        field: impl Into<String>,
        reason: impl Into<String>,
        parameter_names: Vec<String>,
        touches_body: bool,
    ) {
        self.extraction_tracker.issues.push(PendingExtractionIssue {
            field: field.into(),
            reason: reason.into(),
            parameter_names,
            touches_body,
        });
    }

    #[doc(hidden)]
    pub fn record_conditional_path_parameter(
        &mut self,
        candidates: Vec<String>,
        parameter: Parameter,
        must_materialize: bool,
    ) {
        self.extraction_tracker
            .conditional_path_params
            .push(ConditionalPathParam {
                candidates,
                parameter,
                must_materialize,
            });
    }

    #[doc(hidden)]
    pub fn mark_explicit_parameter(&mut self, name: impl Into<String>) {
        self.extraction_tracker
            .explicit_parameters
            .insert(name.into());
    }

    #[doc(hidden)]
    pub fn mark_explicit_parameters_from(&mut self, parameters: &Parameters) {
        for entry in &parameters.0 {
            if let RefOr::Type(param) = entry {
                self.extraction_tracker
                    .explicit_parameters
                    .insert(param.name.clone());
            }
        }
    }

    #[doc(hidden)]
    pub fn mark_explicit_request_body(&mut self) {
        self.extraction_tracker.explicit_request_body = true;
    }

    pub(crate) fn materialize_conditional_path_params(
        &mut self,
        path_parameter_names: &[String],
        existing_path_params: &[Parameter],
    ) {
        let pending = std::mem::take(&mut self.extraction_tracker.conditional_path_params);
        for item in pending {
            let matched = item
                .candidates
                .iter()
                .find(|cand| path_parameter_names.contains(*cand))
                .cloned();
            let target_name = match matched {
                Some(name) => Some(name),
                None if item.must_materialize => item.candidates.into_iter().next(),
                None => None,
            };
            let Some(target_name) = target_name else {
                continue;
            };
            let already_in_op = self.parameters.0.iter().any(|entry| {
                matches!(
                    entry,
                    RefOr::Type(p)
                        if p.parameter_in == crate::ParameterIn::Path && p.name == target_name
                )
            });
            let already_in_item = existing_path_params
                .iter()
                .any(|p| p.parameter_in == crate::ParameterIn::Path && p.name == target_name);
            if !already_in_op && !already_in_item {
                let mut param = item.parameter;
                param.name = target_name;
                param.parameter_in = crate::ParameterIn::Path;
                param.required = crate::Required::True;
                self.parameters.insert(param);
            }
        }
    }

    pub(crate) fn drain_unresolved_extraction_issues(&mut self) -> Vec<(String, String)> {
        let explicit_params = &self.extraction_tracker.explicit_parameters;
        let explicit_body = self.extraction_tracker.explicit_request_body;
        std::mem::take(&mut self.extraction_tracker.issues)
            .into_iter()
            .filter_map(|issue| {
                let has_target = !issue.parameter_names.is_empty() || issue.touches_body;
                let params_resolved = issue.parameter_names.is_empty()
                    || issue
                        .parameter_names
                        .iter()
                        .any(|name| explicit_params.contains(name));
                let body_resolved = !issue.touches_body || explicit_body;
                if has_target && params_resolved && body_resolved {
                    None
                } else {
                    Some((issue.field, issue.reason))
                }
            })
            .collect()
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
        if code == "default" {
            merge_response_slot(
                &mut self.status_tuple_response.untracked_default,
                response.clone(),
                Some(components),
            );
            self.merge_auto_default_response(response, Some(components));
            return;
        }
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
        let untracked_default = self.status_tuple_response.untracked_default.take();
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
                    if let RefOr::Type(res) = &mut entry {
                        if res.description == "Error response" {
                            if let Some(brief) = status_error_brief(*code)
                                .or_else(|| code.canonical_reason().map(str::to_owned))
                            {
                                res.description = brief;
                            }
                        } else if matches!(res.description.as_str(), "" | "Response" | "Redirect")
                            && let Some(reason) = code.canonical_reason()
                        {
                            res.description = reason.into();
                        }
                    }
                    self.responses.insert(code.as_str(), entry);
                }
            }
            for range_key in ["1XX", "2XX", "3XX", "4XX", "5XX"] {
                if explicit_codes.contains(range_key) {
                    continue;
                }
                let Some(existing) = self.responses.get_mut(range_key) else {
                    continue;
                };
                let bodyless = range_key == "1XX";
                let is_redir = range_key == "3XX";
                let is_err = matches!(range_key, "4XX" | "5XX");
                let strip_if_bodyless = |template: &RefOr<Response>| -> RefOr<Response> {
                    if !bodyless {
                        return template.clone();
                    }
                    let mut resolved = match template {
                        RefOr::Type(res) => res.clone(),
                        RefOr::Ref(_) => {
                            match components.and_then(|c| resolve_response_ref(template, c)) {
                                Some(res) => res,
                                None => return template.clone(),
                            }
                        }
                    };
                    resolved.contents.clear();
                    RefOr::Type(resolved)
                };
                if let Some(template) = &tuple_template {
                    merge_into_response(existing, strip_if_bodyless(template), components);
                }
                if is_redir && let Some(redir) = &redirect_template {
                    merge_into_response(existing, strip_if_bodyless(redir), components);
                }
                if is_err && let Some(prob) = &problem_template {
                    merge_into_response(existing, strip_if_bodyless(prob), components);
                }
            }
            if default_is_auto {
                let keep_tuple = tuple_template.filter(|_| !tuple_materialized);
                let keep_problem = problem_template.filter(|_| !problem_materialized);
                let mut remaining: Option<RefOr<Response>> = untracked_default;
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
                        crate::prop_map_remove(&mut self.responses, "default");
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
        self.status_tuple_response.untracked_default = None;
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
            let (bodyless, is_redir, is_err) =
                if let Ok(code) = key.parse::<salvo_core::http::StatusCode>() {
                    (
                        is_bodyless_status(code),
                        code.is_redirection(),
                        code.is_client_error() || code.is_server_error(),
                    )
                } else {
                    match key.as_str() {
                        "1XX" => (true, false, false),
                        "2XX" => (false, false, false),
                        "3XX" => (false, true, false),
                        "4XX" | "5XX" => (false, false, true),
                        _ => continue,
                    }
                };
            let strip_if_bodyless = |template: &RefOr<Response>| -> RefOr<Response> {
                if !bodyless {
                    return template.clone();
                }
                let mut resolved = match template {
                    RefOr::Type(res) => res.clone(),
                    RefOr::Ref(_) => {
                        match components.and_then(|c| resolve_response_ref(template, c)) {
                            Some(res) => res,
                            None => return template.clone(),
                        }
                    }
                };
                resolved.contents.clear();
                RefOr::Type(resolved)
            };
            if let Some(existing) = self.responses.get_mut(&key) {
                if let Some(template) = &tuple_template {
                    merge_into_response(existing, strip_if_bodyless(template), components);
                }
                if is_redir && let Some(redir) = &redirect_template {
                    merge_into_response(existing, strip_if_bodyless(redir), components);
                }
                if is_err && let Some(prob) = &problem_template {
                    merge_into_response(existing, strip_if_bodyless(prob), components);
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
