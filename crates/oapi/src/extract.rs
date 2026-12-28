//! Request extractors for the API operation.
mod parameter;
pub use parameter::*;

mod payload;
pub use payload::*;
pub use salvo_core::extract::{Validate, Validated, ValidatedError, ValidationErrors};

use crate::endpoint::EndpointArgRegister;
use crate::{Components, Operation, Parameters, RequestBody, ToParameters, ToRequestBody};

impl<E> EndpointArgRegister for Validated<E>
where
    E: EndpointArgRegister,
{
    fn register(components: &mut Components, operation: &mut Operation, arg: &str) {
        E::register(components, operation, arg);
    }
}

impl<E> EndpointArgRegister for Option<Validated<E>>
where
    Option<E>: EndpointArgRegister,
{
    fn register(components: &mut Components, operation: &mut Operation, arg: &str) {
        <Option<E> as EndpointArgRegister>::register(components, operation, arg);
    }
}

impl<E> ToRequestBody for Validated<E>
where
    E: ToRequestBody,
{
    fn to_request_body(components: &mut Components) -> RequestBody {
        E::to_request_body(components)
    }
}

impl<'ex, E> ToParameters<'ex> for Validated<E>
where
    E: ToParameters<'ex> + Validate + Send,
{
    fn to_parameters(components: &mut Components) -> Parameters {
        E::to_parameters(components)
    }
}
