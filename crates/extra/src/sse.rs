// Copyright (c) 2018-2020 Sean McArthur
// Licensed under the MIT license http://opensource.org/licenses/MIT
// port from https://github.com/seanmonstar/warp/blob/master/src/filters/sse.rs
//! Middleware for Server-Sent Events (SSE)
//!
//! # Example
//!
//! ```no_run
//! use std::time::Duration;
//! use std::convert::Infallible;
//! use futures_util::stream::iter;
//! use futures_util::Stream;
//!
//! use salvo_core::prelude::*;
//! use salvo_extra::sse::{self, SseEvent};
//!
//! fn sse_events() -> impl Stream<Item = Result<SseEvent, Infallible>> {
//!     iter(vec![
//!         Ok(SseEvent::default().text("unnamed event")),
//!         Ok(
//!             SseEvent::default().name("chat")
//!             .text("chat message")
//!         ),
//!         Ok(
//!             SseEvent::default().id(13.to_string())
//!             .name("chat")
//!             .text("other chat message\nwith next line")
//!             .retry(Duration::from_millis(5000))
//!         )
//!     ])
//! }
//! #[handler]
//! async fn handle(res: &mut Response) {
//!     sse::stream(res, sse_events());
//! }
//! #[tokio::main]
//! async fn main() {
//!     let router = Router::with_path("push-notifications").get(handle);
//!     let acceptor = TcpListener::new("127.0.0.1:8698").bind().await;
//!     Server::new(acceptor).serve(router).await;
//! }
//! ```
//!
//! Each field already is event which can be sent to client.
//! The events with multiple fields can be created by combining fields using tuples.
//!
//! See also the [EventSource](https://developer.mozilla.org/en-US/docs/Web/API/EventSource) API,
//! which specifies the expected behavior of Server Sent Events.

use serde::Serialize;
use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter, Write};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::future;
use futures_util::stream::{Stream, TryStream, TryStreamExt};
use pin_project::pin_project;
use salvo_core::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use tokio::time::{self, Sleep};

use salvo_core::http::Response;

/// Server-sent event data type
#[derive(Clone, Debug)]
enum DataType {
    Text(String),
    Json(String),
}
/// SseError
#[derive(Debug)]
pub struct SseError;

impl Display for SseError {
    #[inline]
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "sse error")
    }
}

impl StdError for SseError {}

/// Error returned when an SSE single-line field contains control characters
/// that would corrupt event-stream framing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SseFieldError {
    /// The `event` name contained `\r` (CR) or `\n` (LF).
    InvalidName,
    /// The `id` value contained `\r` (CR), `\n` (LF), or `\0` (NUL).
    InvalidId,
}

impl Display for SseFieldError {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("SSE event names cannot contain CR or LF"),
            Self::InvalidId => f.write_str("SSE event IDs cannot contain CR, LF, or NUL"),
        }
    }
}

impl StdError for SseFieldError {}

impl From<SseFieldError> for SseError {
    #[inline]
    fn from(_: SseFieldError) -> Self {
        Self
    }
}

impl From<SseFieldError> for salvo_core::Error {
    #[inline]
    fn from(err: SseFieldError) -> Self {
        Self::other(err)
    }
}

/// Server-sent event
#[derive(Default, Clone, Debug)]
pub struct SseEvent {
    name: Option<String>,
    id: Option<String>,
    data: Option<DataType>,
    comment: Option<String>,
    retry: Option<Duration>,
}

impl SseEvent {
    /// Sets Server-sent event data.
    ///
    /// CR, LF, and CRLF line endings are normalized to LF in the event data.
    /// Other whitespace, including leading spaces on each line, is preserved.
    #[inline]
    #[must_use]
    pub fn text<T: Into<String>>(mut self, data: T) -> Self {
        self.data = Some(DataType::Text(data.into()));
        self
    }

    /// Sets Server-sent event data.
    #[inline]
    pub fn json<T: Serialize>(mut self, data: T) -> Result<Self, serde_json::Error> {
        self.data = Some(DataType::Json(serde_json::to_string(&data)?));
        Ok(self)
    }

    /// Sets Server-sent event comment.
    ///
    /// Each line is emitted as a comment, including lines separated by CR or CRLF.
    #[inline]
    #[must_use]
    pub fn comment<T: Into<String>>(mut self, comment: T) -> Self {
        self.comment = Some(comment.into());
        self
    }

    /// Sets Server-sent event event.
    ///
    /// # Panics
    ///
    /// Panics if the event name contains CR or LF. Use [`SseEvent::try_name`]
    /// for fallible validation of untrusted input.
    #[inline]
    #[must_use]
    pub fn name<T: Into<String>>(self, event: T) -> Self {
        match self.try_name(event) {
            Ok(this) => this,
            Err(err) => panic!("{err}"),
        }
    }

    /// Fallibly sets the Server-sent event `event` name, rejecting CR (`\r`)
    /// and LF (`\n`) without panicking.
    #[inline]
    pub fn try_name<T: Into<String>>(mut self, event: T) -> Result<Self, SseFieldError> {
        let event = event.into();
        if event.contains(['\r', '\n']) {
            return Err(SseFieldError::InvalidName);
        }
        self.name = Some(event);
        Ok(self)
    }

    /// Sets Server-sent event retry.
    #[inline]
    #[must_use]
    pub fn retry(mut self, duration: Duration) -> Self {
        self.retry = Some(duration);
        self
    }

    /// Sets Server-sent event id.
    ///
    /// # Panics
    ///
    /// Panics if the ID contains CR, LF, or NUL. Use [`SseEvent::try_id`]
    /// for fallible validation of untrusted input.
    #[inline]
    #[must_use]
    pub fn id<T: Into<String>>(self, id: T) -> Self {
        match self.try_id(id) {
            Ok(this) => this,
            Err(err) => panic!("{err}"),
        }
    }

    /// Fallibly sets the Server-sent event `id`, rejecting CR (`\r`), LF (`\n`),
    /// and NUL (`\0`) without panicking.
    #[inline]
    pub fn try_id<T: Into<String>>(mut self, id: T) -> Result<Self, SseFieldError> {
        let id = id.into();
        if id.contains(['\r', '\n', '\0']) {
            return Err(SseFieldError::InvalidId);
        }
        self.id = Some(id);
        Ok(self)
    }
}

// SSE recognizes CR, LF, and CRLF as line endings. Prefix every logical line,
// including a trailing empty line, so field contents cannot change the framing.
fn write_event_lines(f: &mut Formatter<'_>, prefix: &str, mut value: &str) -> fmt::Result {
    while let Some(index) = value.find(['\r', '\n']) {
        writeln!(f, "{prefix}{}", &value[..index])?;
        let ending_len = if value[index..].starts_with("\r\n") { 2 } else { 1 };
        value = &value[index + ending_len..];
    }
    writeln!(f, "{prefix}{value}")
}

impl Display for SseEvent {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        if let Some(comment) = &self.comment {
            write_event_lines(f, ":", comment)?;
        }

        if let Some(name) = &self.name {
            "event: ".fmt(f)?;
            name.fmt(f)?;
            f.write_char('\n')?;
        }

        match &self.data {
            Some(DataType::Text(data) | DataType::Json(data)) => {
                // RawValue can retain literal line endings even in compact JSON.
                // EventSource removes one space after the colon. Supply that
                // separator explicitly so leading spaces in the value survive.
                write_event_lines(f, "data: ", data)?;
            }
            None => {}
        }

        if let Some(id) = &self.id {
            "id: ".fmt(f)?;
            id.fmt(f)?;
            f.write_char('\n')?;
        }

        if let Some(duration) = &self.retry {
            "retry:".fmt(f)?;

            let secs = duration.as_secs();
            let millis = duration.subsec_millis();

            if secs > 0 {
                // format seconds
                secs.fmt(f)?;

                // pad milliseconds
                if millis < 10 {
                    f.write_str("00")?;
                } else if millis < 100 {
                    f.write_char('0')?;
                }
            }

            // format milliseconds
            millis.fmt(f)?;

            f.write_char('\n')?;
        }

        f.write_char('\n')?;
        Ok(())
    }
}

/// SseKeepAlive
#[allow(missing_debug_implementations)]
#[pin_project]
#[non_exhaustive]
pub struct SseKeepAlive<S> {
    #[pin]
    event_stream: S,
    /// Comment field.
    pub comment: Cow<'static, str>,
    /// Max interval between keep-alive messages.
    pub max_interval: Duration,
    #[pin]
    alive_timer: Sleep,
}

impl<S> SseKeepAlive<S>
where
    S: TryStream<Ok = SseEvent> + Send + 'static,
    S::Error: StdError + Send + Sync + 'static,
{
    /// Creates a new `SseKeepAlive`.
    #[inline]
    #[must_use]
    pub fn new(event_stream: S) -> Self {
        let max_interval = Duration::from_secs(15);
        let alive_timer = time::sleep(max_interval);
        Self {
            event_stream,
            comment: Cow::Borrowed(""),
            max_interval,
            alive_timer,
        }
    }
    /// Customize the interval between keep-alive messages.
    ///
    /// Default is 15 seconds.
    #[inline]
    #[must_use]
    pub fn max_interval(mut self, time: Duration) -> Self {
        self.max_interval = time;
        self.alive_timer = time::sleep(time);
        self
    }

    /// Customize the text of the keep-alive message.
    ///
    /// Default is an empty comment.
    #[inline]
    #[must_use]
    pub fn comment(mut self, comment: impl Into<Cow<'static, str>>) -> Self {
        self.comment = comment.into();
        self
    }

    /// Send stream.
    #[inline]
    pub fn stream(self, res: &mut Response) {
        stream(res, self)
    }
}

#[inline]
fn write_response_headers(res: &mut Response) {
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    // Disable response body caching and reverse-proxy response buffering
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    res.headers_mut()
        .entry("x-accel-buffering")
        .or_insert(HeaderValue::from_static("no"));
}

/// Send event stream.
#[inline]
pub fn stream<S>(res: &mut Response, event_stream: S)
where
    S: TryStream<Ok = SseEvent> + Send + 'static,
    S::Error: StdError + Send + Sync + 'static,
{
    write_response_headers(res);
    let body_stream = event_stream
        .map_err(|e| {
            tracing::error!("sse stream error: {}", e);
            SseError
        })
        .into_stream()
        .and_then(|event| future::ready(Ok(event.to_string())));
    res.stream(body_stream)
}

impl<S> Stream for SseKeepAlive<S>
where
    S: TryStream<Ok = SseEvent> + Send + 'static,
    S::Error: StdError + Send + Sync + 'static,
{
    type Item = Result<SseEvent, SseError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        let mut pin = self.project();
        match pin.event_stream.try_poll_next(cx) {
            Poll::Pending => match Pin::new(&mut pin.alive_timer).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(_) => {
                    // restart timer
                    pin.alive_timer
                        .reset(tokio::time::Instant::now() + *pin.max_interval);
                    let event = SseEvent::default().comment(pin.comment.clone());
                    Poll::Ready(Some(Ok(event)))
                }
            },
            Poll::Ready(Some(Ok(event))) => {
                // restart timer
                pin.alive_timer
                    .reset(tokio::time::Instant::now() + *pin.max_interval);
                Poll::Ready(Some(Ok(event)))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Err(e))) => {
                tracing::error!(error = ?e, "sse::keep error");
                Poll::Ready(Some(Err(SseError)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::time::Duration;

    use salvo_core::test::ResponseExt;
    use tokio_stream;

    use super::*;

    // Apply the event-stream field parsing rules rather than comparing only
    // wire strings: split at the first colon and remove at most one space.
    fn parse_event_fields(wire: &str) -> (String, String, String) {
        let (mut data, mut name, mut id) = (String::new(), String::new(), String::new());
        for line in wire.lines().filter(|line| !line.is_empty() && !line.starts_with(':')) {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "data" => {
                    data.push_str(value);
                    data.push('\n');
                }
                "event" => name = value.to_owned(),
                "id" if !value.contains('\0') => id = value.to_owned(),
                _ => {}
            }
        }
        data.pop();
        (data, name, id)
    }

    #[test]
    fn event_source_parsing_preserves_leading_whitespace() {
        for text in ["", " ", " hello", "  hello", "\thello", "雪", "a\n b", " a\r\n  b\rc\n "] {
            let event = SseEvent::default().text(text).name("  event").id("  id");
            let (data, name, id) = parse_event_fields(&event.to_string());
            assert_eq!(data, text.replace("\r\n", "\n").replace('\r', "\n"));
            assert_eq!(name, "  event");
            assert_eq!(id, "  id");
        }
        for value in ["", " ", " hello", "  hello", "\thello", "雪"] {
            let event = SseEvent::default().text("payload").name(value).id(value);
            let (data, name, id) = parse_event_fields(&event.to_string());
            assert_eq!(data, "payload");
            assert_eq!(name, value);
            assert_eq!(id, value);
        }
    }

    #[test]
    fn raw_json_preserves_event_framing() {
        for ending in ["\n", "\r", "\r\n"] {
            let json = format!("{{{ending}{ending}\"value\":\"雪\"{ending}}}");
            let raw: &serde_json::value::RawValue = serde_json::from_str(&json).unwrap();
            // RawValue retains whitespace even through the compact serializer,
            // both as the whole value and when nested in another JSON value.
            let event = SseEvent::default().json(raw).unwrap().to_string();
            assert_eq!(event, "data: {\ndata: \ndata: \"value\":\"雪\"\ndata: }\n\n");
            let event = SseEvent::default().json([raw]).unwrap().to_string();
            assert_eq!(event, "data: [{\ndata: \ndata: \"value\":\"雪\"\ndata: }]\n\n");
        }
    }

    #[test]
    fn text_and_comments_preserve_all_line_endings() {
        for ending in ["\n", "\r", "\r\n"] {
            let text = format!("hello{ending}{ending}event:admin{ending}data:injected{ending}");
            assert_eq!(
                SseEvent::default().text(&text).to_string(),
                "data: hello\ndata: \ndata: event:admin\ndata: data:injected\ndata: \n\n"
            );
            assert_eq!(
                SseEvent::default().comment(&text).to_string(),
                ":hello\n:\n:event:admin\n:data:injected\n:\n\n"
            );
        }
        assert_eq!(
            SseEvent::default().text("雪\r\n雨\r風\n").to_string(),
            "data: 雪\ndata: 雨\ndata: 風\ndata: \n\n"
        );
        assert_eq!(SseEvent::default().text("").to_string(), "data: \n\n");
        assert_eq!(SseEvent::default().comment("").to_string(), ":\n\n");
    }

    #[test]
    fn single_line_fields_reject_control_characters() {
        for ending in ["\n", "\r", "\r\n"] {
            let value = format!("safe{ending}data:injected");
            assert_eq!(
                SseEvent::default().try_name(&value).unwrap_err(),
                SseFieldError::InvalidName
            );
            assert_eq!(
                SseEvent::default().try_id(&value).unwrap_err(),
                SseFieldError::InvalidId
            );
            assert!(std::panic::catch_unwind(|| SseEvent::default().name(&value)).is_err());
            assert!(std::panic::catch_unwind(|| SseEvent::default().id(&value)).is_err());
        }
        // NUL is rejected in `id` (per WHATWG SSE spec) but permitted in `event` name.
        assert_eq!(
            SseEvent::default().try_id("ignored\0id").unwrap_err(),
            SseFieldError::InvalidId
        );
        assert!(std::panic::catch_unwind(|| SseEvent::default().id("ignored\0id")).is_err());
        assert!(SseEvent::default().try_name("ok\0name").is_ok());

        let valid = SseEvent::default()
            .try_name("chat")
            .unwrap()
            .try_id("42")
            .unwrap()
            .text("hello");
        assert_eq!(valid.to_string(), "event: chat\ndata: hello\nid: 42\n\n");
        assert_eq!(SseEvent::default().try_id("").unwrap().to_string(), "id: \n\n");

        // Error conversions work cleanly with SseError and salvo_core::Error.
        let _: SseError = SseFieldError::InvalidName.into();
        let core_err: salvo_core::Error = SseFieldError::InvalidId.into();
        assert_eq!(core_err.to_string(), "SSE event IDs cannot contain CR, LF, or NUL");
    }

    #[tokio::test]
    async fn test_sse_data() {
        let event_stream = tokio_stream::iter(vec![
            Ok::<_, Infallible>(SseEvent::default().text("1")),
            Ok::<_, Infallible>(SseEvent::default().text("2")),
        ]);
        let mut res = Response::new();
        super::stream(&mut res, event_stream);
        let text = res.take_string().await.unwrap();
        assert!(text.contains("data: 1") && text.contains("data: 2"));
    }

    #[tokio::test]
    async fn test_sse_keep_alive() {
        let event_stream =
            tokio_stream::iter(vec![Ok::<_, Infallible>(SseEvent::default().text("1"))]);
        let mut res = Response::new();
        SseKeepAlive::new(event_stream)
            .comment("love you")
            .max_interval(Duration::from_secs(1))
            .stream(&mut res);
        let text = res.take_string().await.unwrap();
        assert!(text.contains("data: 1"));
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_uses_configured_interval_from_first_heartbeat() {
        let mut cx = Context::from_waker(std::task::Waker::noop());

        for interval in [Duration::from_secs(1), Duration::from_secs(30)] {
            let event_stream = futures_util::stream::pending::<Result<SseEvent, Infallible>>();
            let keep_alive = SseKeepAlive::new(event_stream).max_interval(interval);
            tokio::pin!(keep_alive);

            assert!(keep_alive.as_mut().poll_next(&mut cx).is_pending());
            time::advance(interval - Duration::from_millis(1)).await;
            assert!(keep_alive.as_mut().poll_next(&mut cx).is_pending());
            time::advance(Duration::from_millis(1)).await;
            let Poll::Ready(Some(Ok(event))) = keep_alive.as_mut().poll_next(&mut cx) else {
                panic!("first heartbeat must use the configured interval");
            };
            assert_eq!(event.to_string(), ":\n\n");

            time::advance(interval - Duration::from_millis(1)).await;
            assert!(keep_alive.as_mut().poll_next(&mut cx).is_pending());
            time::advance(Duration::from_millis(1)).await;
            assert!(matches!(
                keep_alive.as_mut().poll_next(&mut cx),
                Poll::Ready(Some(Ok(_)))
            ));
        }
    }

    #[tokio::test]
    async fn test_sse_json() {
        #[derive(Serialize, Debug)]
        struct User {
            name: String,
        }

        let event_stream = tokio_stream::iter(vec![SseEvent::default().json(User {
            name: "jobs".to_owned(),
        })]);
        let mut res = Response::new();
        super::stream(&mut res, event_stream);
        let text = res.take_string().await.unwrap();
        assert!(text.contains(r#"data: {"name":"jobs"}"#));
    }

    #[tokio::test]
    async fn test_sse_comment() {
        let event_stream = tokio_stream::iter(vec![Ok::<_, Infallible>(
            SseEvent::default().comment("comment"),
        )]);
        let mut res = Response::new();
        super::stream(&mut res, event_stream);
        let text = res.take_string().await.unwrap();
        assert!(text.contains(":comment"));
    }

    #[tokio::test]
    async fn test_sse_name() {
        let event_stream =
            tokio_stream::iter(vec![Ok::<_, Infallible>(SseEvent::default().name("evt2"))]);
        let mut res = Response::new();
        super::stream(&mut res, event_stream);
        let text = res.take_string().await.unwrap();
        assert!(text.contains("event: evt2"));
    }

    #[tokio::test]
    async fn test_sse_retry() {
        let event_stream = tokio_stream::iter(vec![Ok::<_, Infallible>(
            SseEvent::default().retry(std::time::Duration::from_secs_f32(1.0)),
        )]);
        let mut res = Response::new();
        super::stream(&mut res, event_stream);
        let text = res.take_string().await.unwrap();
        assert!(text.contains("retry:1000"));

        let event_stream = tokio_stream::iter(vec![Ok::<_, Infallible>(
            SseEvent::default().retry(std::time::Duration::from_secs_f32(1.001)),
        )]);
        let mut res = Response::new();
        super::stream(&mut res, event_stream);
        let text = res.take_string().await.unwrap();
        assert!(text.contains("retry:1001"));
    }

    #[tokio::test]
    async fn test_sse_id() {
        let event_stream =
            tokio_stream::iter(vec![Ok::<_, Infallible>(SseEvent::default().id("jobs"))]);
        let mut res = Response::new();
        super::stream(&mut res, event_stream);
        assert_eq!(res.headers()["x-accel-buffering"], "no");
        let text = res.take_string().await.unwrap();
        assert!(text.contains("id: jobs"));

        // Preserve an explicit caller-provided X-Accel-Buffering value.
        let event_stream =
            tokio_stream::iter(vec![Ok::<_, Infallible>(SseEvent::default().text("ok"))]);
        let mut custom_res = Response::new();
        custom_res
            .headers_mut()
            .insert("x-accel-buffering", HeaderValue::from_static("yes"));
        super::stream(&mut custom_res, event_stream);
        assert_eq!(custom_res.headers()["x-accel-buffering"], "yes");
    }
}
