use std::fmt::Debug;
use std::io::Error as IoError;
use std::str::Utf8Error;

use serde::de::value::Error as DeError;
use thiserror::Error;

use crate::http::{Request, Response, StatusError};
use crate::{BoxedError, Depot, Writer};

/// Result type with `ParseError` as its error type.
pub type ParseResult<T> = Result<T, ParseError>;

/// Errors encountered while reading an HTTP request.
///
/// Deserialization diagnostics can include a field path such as `items[0].name`.
/// A literal key containing path delimiters uses a quoted subscript, so
/// `["user.age"]` identifies one key while `user.age` identifies a nested field.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum ParseError {
    /// Request payload exceeds the configured maximum size.
    #[error("payload too large")]
    PayloadTooLarge,
    /// Request URI query string contains more parameters than the configured limit.
    #[error("query parameter count exceeds limit of {limit}")]
    QueryFieldsExceeded {
        /// Maximum number of query key-value pairs permitted.
        limit: usize,
    },
    /// The Hyper request did not have a valid Content-Type header.
    #[error("the request did not have a valid Content-Type header")]
    InvalidContentType,

    /// The Hyper request's body is empty.
    #[error("the request's body is empty")]
    EmptyBody,

    /// The Hyper request's body is empty.
    #[error("data is not exist")]
    NotExist,

    /// Parse error when parse from str.
    #[error("Parse error when parse from str.")]
    ParseFromStr,

    /// A possible error value when converting a `StatusCode` from a `u16` or `&str`
    /// This error indicates that the supplied input was not a valid number, was less
    /// than 100, or was greater than 999.
    #[error("invalid StatusCode: {0}")]
    InvalidStatusCode(#[from] http::status::InvalidStatusCode),

    /// A possible error value when converting `Method` from bytes.
    #[error("invalid http method: {0}")]
    InvalidMethod(#[from] http::method::InvalidMethod),
    /// An error resulting from a failed attempt to construct a URI.
    #[error("invalid uri: {0}")]
    InvalidUri(#[from] http::uri::InvalidUri),
    /// An error resulting from a failed attempt to construct a URI.
    #[error("invalid uri parts: {0}")]
    InvalidUriParts(#[from] http::uri::InvalidUriParts),
    /// A possible error when converting a `HeaderName` from another type.
    #[error("invalid header name: {0}")]
    InvalidHeaderName(#[from] http::header::InvalidHeaderName),
    /// A possible error when converting a `HeaderValue` from a string or byte slice.
    #[error("invalid header value: {0}")]
    InvalidHeaderValue(#[from] http::header::InvalidHeaderValue),

    /// Deserialize error when parse from request.
    #[error("deserialize error: {0}")]
    Deserialize(#[from] DeError),

    /// DuplicateKey.
    #[error("duplicate key")]
    DuplicateKey,

    /// The Hyper request Content-Type top-level Mime was not `Multipart`.
    #[error("the Hyper request Content-Type top-level Mime was not `Multipart`.")]
    NotMultipart,

    /// The Hyper request Content-Type sub-level Mime was not `FormData`.
    #[error("the Hyper request Content-Type sub-level Mime was not `FormData`.")]
    NotFormData,

    /// InvalidRange.
    #[error("invalid range")]
    InvalidRange,

    /// A multra error. Variant name is kept for backward compatibility.
    #[cfg(feature = "multipart")]
    #[cfg_attr(docsrs, doc(cfg(feature = "multipart")))]
    #[error("multra error: {0}")]
    Multer(#[source] multra::Error),

    /// An I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] IoError),

    /// An error was returned from hyper.
    #[error("hyper error: {0}")]
    Hyper(#[from] hyper::Error),

    /// An error occurred during UTF-8 processing.
    #[error("UTF-8 processing error: {0}")]
    Utf8(#[from] Utf8Error),

    /// Serde json error.
    #[error("serde json error: {0}")]
    SerdeJson(#[from] serde_json::error::Error),

    /// Custom error that does not fall under any other error kind.
    #[error("other error: {0}")]
    Other(BoxedError),
}

#[cfg(feature = "multipart")]
impl From<multra::Error> for ParseError {
    fn from(error: multra::Error) -> Self {
        let mut source: &(dyn std::error::Error + 'static) = &error;
        loop {
            if source.is::<http_body_util::LengthLimitError>()
                || source
                    .downcast_ref::<multra::Error>()
                    .is_some_and(multra::Error::is_limit_exceeded)
            {
                return Self::PayloadTooLarge;
            }
            // io::Error::source can skip its wrapped error itself. Inspect
            // get_ref first so a directly wrapped LengthLimitError is retained.
            let next = source
                .downcast_ref::<IoError>()
                .and_then(|error| {
                    error
                        .get_ref()
                        .map(|error| error as &(dyn std::error::Error + 'static))
                })
                .or_else(|| source.source());
            let Some(next) = next else { break };
            source = next;
        }
        Self::Multer(error)
    }
}

impl ParseError {
    /// Create a custom error.
    pub fn other(error: impl Into<BoxedError>) -> Self {
        Self::Other(error.into())
    }

    pub(crate) fn into_status_error(self) -> StatusError {
        let status = match &self {
            Self::PayloadTooLarge => StatusError::payload_too_large(),
            Self::QueryFieldsExceeded { .. } => StatusError::bad_request()
                .brief("too many query parameters")
                .detail(self.to_string()),
            _ => StatusError::bad_request()
                .brief("parse http data failed")
                .detail(self.to_string()),
        };
        status.cause(self)
    }
}

impl Writer for ParseError {
    async fn write(self, _req: &mut Request, _depot: &mut Depot, res: &mut Response) {
        res.render(self.into_status_error());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;

    #[cfg(feature = "multipart")]
    #[test]
    fn multipart_native_limits_are_payload_too_large() {
        for error in [
            multra::Error::FieldSizeExceeded {
                limit: 1,
                field_name: None,
            },
            multra::Error::StreamSizeExceeded { limit: 1 },
            multra::Error::PreambleSizeExceeded { limit: 1 },
            multra::Error::EpilogueSizeExceeded { limit: 1 },
            multra::Error::HeadersSizeExceeded { limit: 1 },
            multra::Error::BoundaryPaddingSizeExceeded { limit: 1 },
            multra::Error::FieldCountExceeded { limit: 1 },
            multra::Error::HeaderCountExceeded { limit: 1 },
        ] {
            assert!(matches!(
                ParseError::from(error),
                ParseError::PayloadTooLarge
            ));
        }

        for syntax_error in [
            multra::Error::IncompleteHeaders,
            multra::Error::MalformedDelimiter,
            multra::Error::DuplicatePartHeader {
                name: http::header::CONTENT_DISPOSITION,
            },
        ] {
            let parse_error = ParseError::from(syntax_error);
            assert!(matches!(parse_error, ParseError::Multer(_)));
            assert_eq!(
                parse_error.into_status_error().code,
                crate::http::StatusCode::BAD_REQUEST
            );
        }
    }

    #[tokio::test]
    async fn test_write_error() {
        let mut res = Response::default();
        let mut req = Request::default();
        let mut depot = Depot::new();
        let err = ParseError::EmptyBody;
        err.write(&mut req, &mut depot, &mut res).await;
    }
}
