//! Request body extractors.
#[cfg(feature = "multipart")]
mod file;
mod form;
mod json;

#[cfg(feature = "multipart")]
pub use file::{FormFile, FormFiles};
pub use form::FormBody;
pub use json::JsonBody;
