use std::any::TypeId;
use std::fmt::{self, Debug, Formatter};

#[cfg(feature = "rfc9457")]
use salvo_core::http::Problem;
use salvo_core::http::StatusCode;
use salvo_core::prelude::StatusError;
use salvo_core::writing;

use crate::{Components, Operation, Response, ToResponse, ToResponses, ToSchema};

/// Represents an endpoint.
///
/// View [module level documentation](index.html) for more details.
#[derive(Clone, Debug)]
pub struct Endpoint {
    /// The operation information of the endpoint.
    pub operation: Operation,
    /// The OpenApi components section of the endpoint.
    pub components: Components,
}

impl Endpoint {
    /// Creates a new `Endpoint` with the given operation and components.
    #[must_use]
    pub fn new(operation: Operation, components: Components) -> Self {
        Self {
            operation,
            components,
        }
    }
}

/// A trait for endpoint argument register.
pub trait EndpointArgRegister {
    /// Modify the OpenApi components section or current operation information with given argument.
    /// This function is called by macros internal.
    fn register(components: &mut Components, operation: &mut Operation, arg: &str);
}
/// A trait for endpoint return type register.
pub trait EndpointOutRegister {
    /// Modify the OpenApi components section or current operation information with given argument.
    /// This function is called by macros internal.
    fn register(components: &mut Components, operation: &mut Operation);
}

fn merge_response(
    operation: &mut Operation,
    code: &str,
    response: impl Into<crate::RefOr<Response>>,
) {
    let response = response.into();
    match operation.responses.get_mut(code) {
        Some(existing) => crate::operation::merge_into_response(existing, response),
        None => {
            operation.responses.insert(code, response);
        }
    }
}

fn merge_responses(operation: &mut Operation, responses: crate::Responses) {
    for (code, response) in responses {
        merge_response(operation, &code, response);
    }
}

impl<C> EndpointOutRegister for writing::Json<C>
where
    C: ToSchema,
{
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        merge_response(operation, "200", Self::to_response(components));
    }
}
impl<T, E> EndpointOutRegister for Result<T, E>
where
    T: EndpointOutRegister + Send,
    E: EndpointOutRegister + Send,
{
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        T::register(components, operation);
        E::register(components, operation);
    }
}
impl<E> EndpointOutRegister for Result<(), E>
where
    E: EndpointOutRegister + Send,
{
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        merge_response(operation, "200", Response::new("Ok"));
        E::register(components, operation);
    }
}

impl EndpointOutRegister for StatusError {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        merge_responses(operation, Self::to_responses(components));
    }
}

#[cfg(feature = "rfc9457")]
impl<Extensions> EndpointOutRegister for Problem<Extensions>
where
    Extensions: ToSchema + 'static,
{
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        let mut responses = Self::to_responses(components);
        if let Some(problem_default) = responses.remove("default") {
            operation.record_problem_response(problem_default);
        }
        merge_responses(operation, responses);
    }
}
impl EndpointOutRegister for StatusCode {
    fn register(components: &mut Components, operation: &mut Operation) {
        for code in [
            Self::CONTINUE,
            Self::SWITCHING_PROTOCOLS,
            Self::PROCESSING,
            Self::EARLY_HINTS,
            Self::OK,
            Self::CREATED,
            Self::ACCEPTED,
            Self::NON_AUTHORITATIVE_INFORMATION,
            Self::NO_CONTENT,
            Self::RESET_CONTENT,
            Self::PARTIAL_CONTENT,
            Self::MULTI_STATUS,
            Self::ALREADY_REPORTED,
            Self::IM_USED,
            Self::MULTIPLE_CHOICES,
            Self::MOVED_PERMANENTLY,
            Self::FOUND,
            Self::SEE_OTHER,
            Self::NOT_MODIFIED,
            Self::USE_PROXY,
            Self::TEMPORARY_REDIRECT,
            Self::PERMANENT_REDIRECT,
            Self::TOO_EARLY,
        ] {
            merge_response(
                operation,
                code.as_str(),
                Response::new(
                    code.canonical_reason()
                        .unwrap_or("No further explanation is available."),
                ),
            );
        }
        merge_responses(operation, StatusError::to_responses(components));
    }
}
impl EndpointOutRegister for salvo_core::Error {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        merge_responses(operation, Self::to_responses(components));
    }
}

impl EndpointOutRegister for &str {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        merge_response(
            operation,
            "200",
            Response::new("Ok").add_content("text/plain", String::to_schema(components)),
        );
    }
}
impl EndpointOutRegister for String {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        merge_response(
            operation,
            "200",
            Response::new("Ok").add_content("text/plain", Self::to_schema(components)),
        );
    }
}
impl EndpointOutRegister for &String {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        merge_response(
            operation,
            "200",
            Response::new("Ok").add_content("text/plain", String::to_schema(components)),
        );
    }
}

impl EndpointOutRegister for std::convert::Infallible {
    #[inline]
    fn register(_components: &mut Components, _operation: &mut Operation) {}
}

impl<T> EndpointOutRegister for Option<T>
where
    T: EndpointOutRegister,
{
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        T::register(components, operation);
        operation
            .responses
            .entry("404".to_owned())
            .or_insert_with(|| Response::new("Not Found").into());
    }
}

impl<C> EndpointOutRegister for writing::Text<C>
where
    C: AsRef<str>,
{
    fn register(components: &mut Components, operation: &mut Operation) {
        let text_schema = String::to_schema(components);
        let json_schema = serde_json::Value::to_schema(components);
        let mut response = Response::new("Ok");
        for media_type in [
            "text/plain",
            "text/html",
            "application/xml",
            "text/javascript",
            "text/css",
            "text/csv",
            "application/atom+xml",
            "application/rss+xml",
            "application/rdf+xml",
        ] {
            response = response.add_content(media_type, crate::Content::new(text_schema.clone()));
        }
        response = response.add_content("application/json", crate::Content::new(json_schema));
        merge_response(operation, "200", response);
    }
}

impl EndpointOutRegister for writing::Redirect {
    fn register(_components: &mut Components, operation: &mut Operation) {
        let location = crate::Header::default().description("Redirect target URI.");
        operation.record_redirect_response(
            Response::new("Redirect")
                .add_header("Location", location.clone())
                .into(),
        );
        for code in [
            StatusCode::MULTIPLE_CHOICES,
            StatusCode::MOVED_PERMANENTLY,
            StatusCode::FOUND,
            StatusCode::SEE_OTHER,
            StatusCode::NOT_MODIFIED,
            StatusCode::USE_PROXY,
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            merge_response(
                operation,
                code.as_str(),
                Response::new(code.canonical_reason().unwrap_or("Redirect"))
                    .add_header("Location", location.clone()),
            );
        }
    }
}

impl EndpointOutRegister for salvo_core::fs::NamedFile {
    fn register(components: &mut Components, operation: &mut Operation) {
        // `NamedFile::send_with_method` infers `Content-Type` dynamically at runtime and
        // serves `200 OK`, `206 Partial Content`, `304 Not Modified`, `400 Bad Request`,
        // `412 Precondition Failed`, `416 Range Not Satisfiable`, or `500 Internal Server Error`.
        let binary_schema = crate::Schema::from(
            crate::Object::with_type(crate::BasicType::String)
                .format(crate::SchemaFormat::KnownFormat(crate::KnownFormat::Binary)),
        );
        merge_response(
            operation,
            "200",
            Response::new("OK").add_content("*/*", crate::Content::new(binary_schema.clone())),
        );
        merge_response(
            operation,
            "206",
            Response::new("Partial Content")
                .add_content("*/*", crate::Content::new(binary_schema))
                .add_header(
                    "Content-Range",
                    crate::Header::default()
                        .description("Byte range of the returned partial representation."),
                ),
        );
        merge_response(operation, "304", Response::new("Not Modified"));
        merge_response(operation, "400", Response::new("Bad Request"));
        merge_response(operation, "412", Response::new("Precondition Failed"));
        merge_response(
            operation,
            "416",
            Response::new("Range Not Satisfiable").add_header(
                "Content-Range",
                crate::Header::default()
                    .description("Unsatisfied byte range and current representation length."),
            ),
        );
        merge_response(
            operation,
            "500",
            Response::new("Internal Server Error").add_content(
                "application/json",
                crate::Content::new(StatusError::to_schema(components)),
            ),
        );
    }
}

impl<T> EndpointOutRegister for (StatusCode, T)
where
    T: EndpointOutRegister,
{
    fn register(components: &mut Components, operation: &mut Operation) {
        let mut inner = Operation::new();
        T::register(components, &mut inner);
        if let Some(tuple_from_inner) = inner.status_tuple_response.tuple.take() {
            operation.record_tuple_response(tuple_from_inner);
        }
        #[cfg(feature = "rfc9457")]
        if let Some(problem_from_inner) = inner.status_tuple_response.problem.take() {
            operation.record_problem_response(problem_from_inner);
        }
        if let Some(redirect_from_inner) = inner.status_tuple_response.redirect.take() {
            operation.record_redirect_response(redirect_from_inner);
        }
        let _ = inner.responses.remove("default");
        if let Some(mut response) = inner.responses.remove("200") {
            if let crate::RefOr::Type(res) = &mut response
                && res.description == "Ok"
            {
                res.description = "Response".into();
            }
            operation.record_tuple_response(response);
        }
        for (code, response) in inner.responses {
            match operation.responses.get_mut(&code) {
                Some(existing) => crate::operation::merge_into_response(existing, response),
                None => {
                    operation.responses.insert(code, response);
                }
            }
        }
    }
}

impl EndpointOutRegister for (StatusCode, ()) {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        StatusCode::register(components, operation);
    }
}

/// A registry for all endpoints.
#[doc(hidden)]
#[non_exhaustive]
pub struct EndpointRegistry {
    /// The type id of the endpoint.
    pub type_id: fn() -> TypeId,
    /// The creator of the endpoint.
    pub creator: fn() -> Endpoint,
}

impl Debug for EndpointRegistry {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointRegistry").finish()
    }
}

impl EndpointRegistry {
    /// Save the endpoint information to the registry.
    pub const fn save(type_id: fn() -> TypeId, creator: fn() -> Endpoint) -> Self {
        Self { type_id, creator }
    }
    /// Find the endpoint information from the registry.
    #[must_use]
    pub fn find(type_id: &TypeId) -> Option<fn() -> Endpoint> {
        for record in inventory::iter::<Self> {
            if (record.type_id)() == *type_id {
                return Some(record.creator);
            }
        }
        None
    }
}
inventory::collect!(EndpointRegistry);

#[cfg(feature = "anyhow")]
impl EndpointOutRegister for anyhow::Error {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        StatusError::register(components, operation);
    }
}

#[cfg(feature = "eyre")]
impl EndpointOutRegister for eyre::Report {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        StatusError::register(components, operation);
    }
}
