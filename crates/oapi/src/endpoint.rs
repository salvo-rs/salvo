#[cfg(feature = "rfc9457")]
use salvo_core::http::Problem;
use salvo_core::http::StatusCode;
use salvo_core::prelude::StatusError;
use salvo_core::writing;

use crate::{Components, Content, Operation, Response, ToResponse, ToResponses, ToSchema};

/// Function pointer exposed via [`salvo_core::Handler::type_data`] to build an
/// endpoint's [`Operation`] while registering its schemas directly into [`Components`].
pub type EndpointCreator = fn(&mut Components) -> Operation;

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

    /// Register an optional wrapper (`Option<Self>`) around this endpoint argument.
    ///
    /// The default implementation delegates to [`Self::register`] on a scratch [`Operation`] and
    /// relaxes parameter and request-body requiredness to
    /// [`Required::False`](crate::Required::False).
    fn register_optional(components: &mut Components, operation: &mut Operation, arg: &str) {
        crate::extract::register_optional_default::<Self>(components, operation, arg);
    }
}

impl<T> EndpointArgRegister for Option<T>
where
    T: EndpointArgRegister,
{
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation, arg: &str) {
        T::register_optional(components, operation, arg);
    }

    #[inline]
    fn register_optional(components: &mut Components, operation: &mut Operation, arg: &str) {
        T::register_optional(components, operation, arg);
    }
}
/// A trait for endpoint return type register.
pub trait EndpointOutRegister {
    /// Modify the OpenApi components section or current operation information with given argument.
    /// This function is called by macros internal.
    fn register(components: &mut Components, operation: &mut Operation);
}

impl<C> EndpointOutRegister for writing::Json<C>
where
    C: ToSchema,
{
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        let response = Self::to_response(components);
        operation.merge_response(components, "200", response);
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
        operation.merge_response(components, "200", Response::new("Ok"));
        E::register(components, operation);
    }
}

impl EndpointOutRegister for StatusError {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        let mut responses = Self::to_responses(components);
        if let Some(error_default) = crate::prop_map_remove(&mut responses, "default") {
            operation.record_problem_response(components, error_default);
        }
        operation.merge_responses(components, responses);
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
        if let Some(problem_default) = crate::prop_map_remove(&mut responses, "default") {
            operation.record_problem_response(components, problem_default);
        }
        operation.merge_responses(components, responses);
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
            operation.merge_response(
                components,
                code.as_str(),
                Response::new(
                    code.canonical_reason()
                        .unwrap_or("No further explanation is available."),
                ),
            );
        }
        let status_error_schema = StatusError::to_schema(components);
        for err in [
            StatusError::bad_request(),
            StatusError::unauthorized(),
            StatusError::payment_required(),
            StatusError::forbidden(),
            StatusError::not_found(),
            StatusError::method_not_allowed(),
            StatusError::not_acceptable(),
            StatusError::proxy_authentication_required(),
            StatusError::request_timeout(),
            StatusError::conflict(),
            StatusError::gone(),
            StatusError::length_required(),
            StatusError::precondition_failed(),
            StatusError::payload_too_large(),
            StatusError::uri_too_long(),
            StatusError::unsupported_media_type(),
            StatusError::range_not_satisfiable(),
            StatusError::expectation_failed(),
            StatusError::im_a_teapot(),
            StatusError::misdirected_request(),
            StatusError::unprocessable_entity(),
            StatusError::locked(),
            StatusError::failed_dependency(),
            StatusError::upgrade_required(),
            StatusError::precondition_required(),
            StatusError::too_many_requests(),
            StatusError::request_header_fields_too_large(),
            StatusError::unavailable_for_legal_reasons(),
            StatusError::internal_server_error(),
            StatusError::not_implemented(),
            StatusError::bad_gateway(),
            StatusError::service_unavailable(),
            StatusError::gateway_timeout(),
            StatusError::http_version_not_supported(),
            StatusError::variant_also_negotiates(),
            StatusError::insufficient_storage(),
            StatusError::loop_detected(),
            StatusError::not_extended(),
            StatusError::network_authentication_required(),
        ] {
            operation.merge_response(
                components,
                err.code.as_str(),
                Response::new(err.brief).add_content(
                    "application/json",
                    Content::new(status_error_schema.clone()),
                ),
            );
        }
    }
}
impl EndpointOutRegister for salvo_core::Error {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        StatusError::register(components, operation);
    }
}

impl EndpointOutRegister for &str {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        let schema = String::to_schema(components);
        operation.merge_response(
            components,
            "200",
            Response::new("Ok").add_content("text/plain", schema),
        );
    }
}
impl EndpointOutRegister for String {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        let schema = Self::to_schema(components);
        operation.merge_response(
            components,
            "200",
            Response::new("Ok").add_content("text/plain", schema),
        );
    }
}
impl EndpointOutRegister for &String {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        let schema = String::to_schema(components);
        operation.merge_response(
            components,
            "200",
            Response::new("Ok").add_content("text/plain", schema),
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
        operation.merge_response(components, "200", response);
    }
}

impl EndpointOutRegister for writing::Redirect {
    fn register(components: &mut Components, operation: &mut Operation) {
        let location = crate::Header::default().description("Redirect target URI.");
        operation.record_redirect_response(
            components,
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
            operation.merge_response(
                components,
                code.as_str(),
                Response::new(code.canonical_reason().unwrap_or("Redirect"))
                    .add_header("Location", location.clone()),
            );
        }
    }
}

#[cfg(feature = "fs")]
#[cfg_attr(docsrs, doc(cfg(feature = "fs")))]
impl EndpointOutRegister for salvo_core::fs::NamedFile {
    fn register(components: &mut Components, operation: &mut Operation) {
        // `NamedFile::send_with_method` infers `Content-Type` dynamically at runtime and
        // serves `200 OK`, `206 Partial Content`, `304 Not Modified`, `400 Bad Request`,
        // `412 Precondition Failed`, `416 Range Not Satisfiable`, or `500 Internal Server Error`.
        let binary_schema = crate::Schema::from(
            crate::Object::with_type(crate::BasicType::String)
                .format(crate::SchemaFormat::KnownFormat(crate::KnownFormat::Binary)),
        );
        let status_error_schema = StatusError::to_schema(components);
        operation.merge_response(
            components,
            "200",
            Response::new("OK").add_content("*/*", crate::Content::new(binary_schema.clone())),
        );
        operation.merge_response(
            components,
            "206",
            Response::new("Partial Content")
                .add_content("*/*", crate::Content::new(binary_schema))
                .add_header(
                    "Content-Range",
                    crate::Header::default()
                        .description("Byte range of the returned partial representation."),
                ),
        );
        operation.merge_response(components, "304", Response::new("Not Modified"));
        operation.merge_response(components, "400", Response::new("Bad Request"));
        operation.merge_response(components, "412", Response::new("Precondition Failed"));
        operation.merge_response(
            components,
            "416",
            Response::new("Range Not Satisfiable").add_header(
                "Content-Range",
                crate::Header::default()
                    .description("Unsatisfied byte range and current representation length."),
            ),
        );
        operation.merge_response(
            components,
            "500",
            Response::new("Internal Server Error")
                .add_content("application/json", crate::Content::new(status_error_schema)),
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
        let default_was_auto = inner.status_tuple_response.auto_default.is_some()
            && inner.responses.get("default") == inner.status_tuple_response.auto_default.as_ref();
        if let Some(tuple_from_inner) = inner.status_tuple_response.tuple.take() {
            operation.record_tuple_response(components, tuple_from_inner);
        }
        if let Some(problem_from_inner) = inner.status_tuple_response.problem.take() {
            operation.record_problem_response(components, problem_from_inner);
        }
        if let Some(redirect_from_inner) = inner.status_tuple_response.redirect.take() {
            operation.record_redirect_response(components, redirect_from_inner);
        }
        if let Some(untracked_default) = inner.status_tuple_response.untracked_default.take() {
            operation.record_tuple_response(components, untracked_default);
        }
        if let Some(default_response) = crate::prop_map_remove(&mut inner.responses, "default")
            && !default_was_auto
        {
            operation.record_tuple_response(components, default_response);
        }
        if let Some(mut response) = crate::prop_map_remove(&mut inner.responses, "200") {
            if let crate::RefOr::Type(res) = &mut response
                && res.description == "Ok"
            {
                res.description = "Response".into();
            }
            operation.record_tuple_response(components, response);
        }
        for (code, response) in inner.responses {
            operation.merge_response(components, &code, response);
        }
    }
}

impl EndpointOutRegister for (StatusCode, ()) {
    #[inline]
    fn register(components: &mut Components, operation: &mut Operation) {
        StatusCode::register(components, operation);
    }
}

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
