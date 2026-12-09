//! Writer trait and its implementations.

mod json;
mod redirect;
mod seek;
mod text;

use std::borrow::Cow;

use bytes::Bytes;
use http::header::{AsHeaderName, IntoHeaderName};
use http::{HeaderMap, StatusCode};
pub use json::Json;
pub use redirect::Redirect;
pub use seek::ReadSeeker;
pub use text::Text;

use crate::http::header::{CONTENT_TYPE, HeaderValue};
use crate::{Depot, Request, Response};

/// `Writer` is used to write data to [`Response`].
///
/// `Writer` requires the use of [`Depot`] and [`Request`], which allows for greater flexibility.
/// For scenarios that do not require this flexibility, [`Scribe`] can be used, for example
/// [`Text`], [`Json`] are implemented from [`Scribe`].
pub trait Writer {
    /// Write data to [`Response`].
    #[must_use = "write future must be used"]
    fn write(
        self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
    ) -> impl Future<Output = ()> + Send;
}

/// `Scribe` is used to write data to [`Response`].
///
/// `Scribe` is simpler than [`Writer`] and it implements [`Writer`]. It does not require the use of
/// Depot and Request.
///
/// There are several built-in implementations of the `Scribe` trait.
///
/// # Body semantics: replace or append?
///
/// Each `Scribe` decides for itself how to interact with body bytes that were
/// already written to the response — the framework does not impose one rule:
///
/// - **Whole-document scribes replace.** [`Json`] emits one complete JSON document; two
///   concatenated documents would be invalid, so rendering `Json` replaces any previously buffered
///   body bytes.
/// - **Incremental scribes append.** A scribe that adds a footer to a page, or emits one NDJSON
///   record per call, should append via [`Response::write_body`] — concatenation *is* its output
///   format. The text-like scribes (`&str`, `String`, [`Text`]) append for this reason.
///
/// When implementing your own `Scribe`, pick the semantics that make the final
/// body valid in your format: use [`Response::write_body`] to append, or replace
/// the buffered body (see how [`Json`] does it) when your output is a complete
/// document.
pub trait Scribe {
    /// Render data to [`Response`].
    fn render(self, res: &mut Response);
}
impl<P> Writer for P
where
    P: Scribe + Sized + Send,
{
    #[inline]
    async fn write(self, _req: &mut Request, _depot: &mut Depot, res: &mut Response) {
        self.render(res)
    }
}

impl<T> Writer for Option<T>
where
    T: Writer + Send,
{
    #[inline]
    async fn write(self, req: &mut Request, depot: &mut Depot, res: &mut Response) {
        match self {
            Some(v) => v.write(req, depot, res).await,
            None => {
                res.status_code(StatusCode::NOT_FOUND);
            }
        }
    }
}

impl<T, E> Writer for Result<T, E>
where
    T: Writer + Send,
    E: Writer + Send,
{
    #[inline]
    async fn write(self, req: &mut Request, depot: &mut Depot, res: &mut Response) {
        match self {
            Ok(v) => {
                v.write(req, depot, res).await;
            }
            Err(e) => {
                e.write(req, depot, res).await;
            }
        }
    }
}

#[allow(clippy::unit_arg)]
impl Scribe for () {
    #[inline]
    fn render(self, _res: &mut Response) {}
}

impl Scribe for StatusCode {
    #[inline]
    fn render(self, res: &mut Response) {
        res.status_code(self);
    }
}

impl Scribe for &str {
    #[inline]
    fn render(self, res: &mut Response) {
        try_set_header(
            &mut res.headers,
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        let _ = res.write_body(Bytes::copy_from_slice(self.as_bytes()));
    }
}
impl Scribe for &String {
    #[inline]
    fn render(self, res: &mut Response) {
        try_set_header(
            &mut res.headers,
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        let _ = res.write_body(self.clone());
    }
}
impl Scribe for String {
    #[inline]
    fn render(self, res: &mut Response) {
        try_set_header(
            &mut res.headers,
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        let _ = res.write_body(self);
    }
}
impl Scribe for Cow<'_, str> {
    #[inline]
    fn render(self, res: &mut Response) {
        try_set_header(
            &mut res.headers,
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        match self {
            Cow::Borrowed(s) => {
                let _ = res.write_body(Bytes::copy_from_slice(s.as_bytes()));
            }
            Cow::Owned(s) => {
                let _ = res.write_body(s);
            }
        }
    }
}
impl Scribe for Bytes {
    #[inline]
    fn render(self, res: &mut Response) {
        try_set_header(
            &mut res.headers,
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        let _ = res.write_body(self);
    }
}
impl Scribe for Vec<u8> {
    #[inline]
    fn render(self, res: &mut Response) {
        try_set_header(
            &mut res.headers,
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        let _ = res.write_body(self);
    }
}
impl Scribe for &[u8] {
    #[inline]
    fn render(self, res: &mut Response) {
        try_set_header(
            &mut res.headers,
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        let _ = res.write_body(Bytes::copy_from_slice(self));
    }
}
impl Scribe for std::convert::Infallible {
    #[inline]
    fn render(self, _res: &mut Response) {}
}

macro_rules! writer_tuple_impls {
    ($(
        $Tuple:tt {
            $(($idx:tt) -> $T:ident,)+
        }
    )+) => {$(
        impl<$($T,)+> Writer for ($($T,)+) where $($T: Writer + Send,)+
        {
            async fn write(self, req: &mut Request, depot: &mut Depot, res: &mut Response) {
                $(
                    self.$idx.write(req, depot, res).await;
                )+
            }
        })+
    }
}

crate::for_each_tuple!(writer_tuple_impls);

#[inline(always)]
fn try_set_header<K, V>(headers: &mut HeaderMap<V>, key: K, val: V)
where
    K: IntoHeaderName,
    for<'a> &'a K: AsHeaderName,
{
    if !headers.contains_key(&key) {
        let _ = headers.insert(key, val);
    }
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;
    use crate::test::{ResponseExt, TestClient};

    #[tokio::test]
    async fn test_write_str() {
        #[handler]
        async fn test() -> &'static str {
            "hello"
        }

        let router = Router::new().push(Router::with_path("test").get(test));

        let mut res = TestClient::get("http://127.0.0.1:8698/test")
            .send(router)
            .await;
        assert_eq!(res.take_string().await.unwrap(), "hello");
        assert_eq!(
            res.headers().get("content-type").unwrap(),
            "text/plain; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn test_write_string() {
        #[handler]
        async fn test() -> String {
            "hello".to_owned()
        }

        let router = Router::new().push(Router::with_path("test").get(test));
        let mut res = TestClient::get("http://127.0.0.1:8698/test")
            .send(router)
            .await;
        assert_eq!(res.take_string().await.unwrap(), "hello");
        assert_eq!(
            res.headers().get("content-type").unwrap(),
            "text/plain; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn test_write_binary_and_cow_scribes() {
        #[handler]
        async fn get_bytes() -> super::Bytes {
            super::Bytes::from_static(b"raw-bytes")
        }
        #[handler]
        async fn get_vec() -> Vec<u8> {
            b"vec-bytes".to_vec()
        }
        #[handler]
        async fn get_slice() -> &'static [u8] {
            b"slice-bytes"
        }
        #[handler]
        async fn get_cow() -> Option<super::Cow<'static, str>> {
            Some(super::Cow::Borrowed("cow-str"))
        }

        let service = Service::new(
            Router::new()
                .push(Router::with_path("bytes").get(get_bytes))
                .push(Router::with_path("vec").get(get_vec))
                .push(Router::with_path("slice").get(get_slice))
                .push(Router::with_path("cow").get(get_cow)),
        );

        for (path, expected, expected_ct) in [
            ("bytes", "raw-bytes", "application/octet-stream"),
            ("vec", "vec-bytes", "application/octet-stream"),
            ("slice", "slice-bytes", "application/octet-stream"),
            ("cow", "cow-str", "text/plain; charset=utf-8"),
        ] {
            let mut res = TestClient::get(format!("http://127.0.0.1:8698/{path}"))
                .send(&service)
                .await;
            assert_eq!(res.take_string().await.unwrap(), expected);
            assert_eq!(res.headers().get("content-type").unwrap(), expected_ct);
        }
    }

    #[tokio::test]
    async fn option_writer_supports_non_scribe_async_writers() {
        struct CustomAsyncWriter(&'static str);
        impl Writer for CustomAsyncWriter {
            async fn write(self, _req: &mut Request, _depot: &mut Depot, res: &mut Response) {
                res.status_code(StatusCode::CREATED);
                res.render(self.0);
            }
        }

        #[handler]
        async fn some_writer() -> Option<Result<CustomAsyncWriter, StatusError>> {
            Some(Ok(CustomAsyncWriter("created-via-option-writer")))
        }

        #[handler]
        async fn none_writer() -> Option<CustomAsyncWriter> {
            None
        }

        let service = Service::new(
            Router::new()
                .push(Router::with_path("some").get(some_writer))
                .push(Router::with_path("none").get(none_writer)),
        );

        let mut some_res = TestClient::get("http://127.0.0.1:8698/some")
            .send(&service)
            .await;
        assert_eq!(some_res.status_code, Some(StatusCode::CREATED));
        assert_eq!(
            some_res.take_string().await.unwrap(),
            "created-via-option-writer"
        );

        let none_res = TestClient::get("http://127.0.0.1:8698/none")
            .send(&service)
            .await;
        assert_eq!(none_res.status_code, Some(StatusCode::NOT_FOUND));
    }
}
