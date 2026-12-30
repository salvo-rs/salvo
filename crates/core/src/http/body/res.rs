use std::collections::VecDeque;
use std::fmt::{self, Debug};
use std::io::{Error as IoError, Result as IoResult};
use std::pin::Pin;
use std::task::{self, Context, Poll, ready};

use bytes::Bytes;
use futures_channel::{mpsc, oneshot};
use futures_util::future::FusedFuture;
use futures_util::stream::{BoxStream, FusedStream, Stream, TryStreamExt};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use sync_wrapper::SyncWrapper;

use crate::error::BoxedError;
use crate::http::body::{BodyReceiver, BodySender, BytesFrame, ObservedBody};
use crate::prelude::StatusError;

/// Borrowed view of an in-memory [`ResBody`], returned by [`ResBody::as_buffered`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferedBody<'a> {
    /// An empty body (`ResBody::None`).
    None,
    /// A single contiguous byte buffer (`ResBody::Once`).
    Once(&'a Bytes),
    /// A queue of byte buffers (`ResBody::Chunks`).
    Chunks(&'a VecDeque<Bytes>),
}

/// The body of an outgoing HTTP response.
///
/// Small, known bodies can be stored as one buffer or a queue of buffers.
/// Bodies whose size is not known up front can be backed by Hyper, a boxed
/// [`Body`], a [`Stream`], or the sender/receiver pair created by
/// [`ResBody::channel`].
#[non_exhaustive]
#[derive(Default)]
pub enum ResBody {
    /// No response body.
    #[default]
    None,
    /// A response body held in one byte buffer.
    Once(Bytes),
    /// An ordered queue of byte buffers.
    Chunks(VecDeque<Bytes>),
    /// Hyper's incoming streaming body, typically used when proxying a response.
    Hyper(Incoming),
    /// A type-erased custom body implementation.
    Boxed(Pin<Box<dyn Body<Data = Bytes, Error = BoxedError> + Send + Sync + 'static>>),
    /// A stream of data or trailer frames.
    Stream(SyncWrapper<BoxStream<'static, Result<BytesFrame, BoxedError>>>),
    /// The receiver half of a body channel created by [`ResBody::channel`].
    Channel(BodyReceiver),
    /// An error deferred to the service's catcher instead of sent as body data.
    Error(StatusError),
    /// A body wrapped by [`ResBody::observe`].
    #[doc(hidden)]
    Observed(Box<ObservedBody>),
}
impl ResBody {
    /// Returns true if the body is not set.
    #[inline]
    pub fn is_none(&self) -> bool {
        matches!(*self, Self::None)
    }
    /// Returns true if the body contains one byte buffer.
    #[inline]
    pub fn is_once(&self) -> bool {
        matches!(*self, Self::Once(_))
    }
    /// Returns true if the body contains queued chunks.
    #[inline]
    pub fn is_chunks(&self) -> bool {
        matches!(*self, Self::Chunks(_))
    }
    /// Returns true if the body is Hyper's default incoming body type.
    #[inline]
    pub fn is_hyper(&self) -> bool {
        matches!(*self, Self::Hyper(_))
    }
    /// Returns true if the body is boxed.
    #[inline]
    pub fn is_boxed(&self) -> bool {
        matches!(*self, Self::Boxed(_))
    }
    /// Returns true if the body is a stream.
    #[inline]
    pub fn is_stream(&self) -> bool {
        matches!(*self, Self::Stream(_))
    }
    /// Returns true if the body is a channel.
    #[inline]
    pub fn is_channel(&self) -> bool {
        matches!(*self, Self::Channel { .. })
    }
    /// Returns true if the body is an error to process in a catcher.
    pub fn is_error(&self) -> bool {
        matches!(*self, Self::Error(_))
    }

    /// Creates a response body from a stream of frames.
    ///
    /// Stream items may be data values convertible into [`BytesFrame`] or
    /// explicit trailer frames. Stream errors are converted into
    /// [`BoxedError`].
    pub fn stream<S, O, E>(stream: S) -> Self
    where
        S: Stream<Item = Result<O, E>> + Send + 'static,
        O: Into<BytesFrame> + 'static,
        E: Into<BoxedError> + 'static,
    {
        let mapped = stream.map_ok(Into::into).map_err(Into::into);
        Self::Stream(SyncWrapper::new(Box::pin(mapped)))
    }

    /// Creates a channel-backed body and its sender half.
    ///
    /// The returned [`BodySender`] applies backpressure while another task
    /// produces chunks or trailers.
    pub fn channel() -> (BodySender, Self) {
        let (data_tx, data_rx) = mpsc::channel(0);
        let (trailers_tx, trailers_rx) = oneshot::channel();

        let tx = BodySender {
            data_tx,
            trailers_tx: Some(trailers_tx),
        };
        let rx = Self::Channel(BodyReceiver {
            data_rx,
            trailers_rx,
        });

        (tx, rx)
    }

    /// Inspects the underlying buffered bytes without consuming the body,
    /// peeling any [`ResBody::observe`] wrappers.
    ///
    /// Returns `None` for streaming, channel, Hyper, custom boxed, and deferred error bodies.
    #[inline]
    #[must_use]
    pub fn as_buffered(&self) -> Option<BufferedBody<'_>> {
        let mut current = self;
        loop {
            match current {
                Self::None => return Some(BufferedBody::None),
                Self::Once(bytes) => return Some(BufferedBody::Once(bytes)),
                Self::Chunks(chunks) => return Some(BufferedBody::Chunks(chunks)),
                Self::Observed(observed) => {
                    if observed.ended {
                        return Some(BufferedBody::None);
                    }
                    current = &observed.inner;
                }
                Self::Hyper(_)
                | Self::Boxed(_)
                | Self::Stream(_)
                | Self::Channel(_)
                | Self::Error(_) => return None,
            }
        }
    }

    /// Returns the exact body size when it is known without consuming the body.
    ///
    /// Boxed and observed bodies retain exact size hints, including observed buffered bodies.
    /// Streams, channels, Hyper bodies and deferred errors return `None`.
    #[inline]
    pub fn size(&self) -> Option<u64> {
        let mut current = self;
        loop {
            match current {
                Self::None => return Some(0),
                Self::Once(bytes) => return Some(bytes.len() as u64),
                Self::Chunks(chunks) => {
                    return Some(chunks.iter().map(|bytes| bytes.len() as u64).sum());
                }
                Self::Boxed(body) => return body.size_hint().exact(),
                Self::Observed(observed) => {
                    if observed.ended {
                        return Some(0);
                    }
                    current = &observed.inner;
                }
                Self::Hyper(_) | Self::Stream(_) | Self::Channel { .. } | Self::Error(_) => {
                    return None;
                }
            }
        }
    }

    /// Replaces this body with [`ResBody::None`] and returns the previous body.
    #[inline]
    #[must_use]
    pub fn take(&mut self) -> Self {
        std::mem::replace(self, Self::None)
    }
}

impl Body for ResBody {
    type Data = Bytes;
    type Error = IoError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, <Self as Body>::Error>>> {
        match self.get_mut() {
            Self::None | Self::Error(_) => Poll::Ready(None),
            Self::Once(bytes) => {
                if bytes.is_empty() {
                    Poll::Ready(None)
                } else {
                    let bytes = std::mem::take(bytes);
                    Poll::Ready(Some(Ok(Frame::data(bytes))))
                }
            }
            Self::Chunks(chunks) => {
                Poll::Ready(chunks.pop_front().map(|bytes| Ok(Frame::data(bytes))))
            }
            Self::Hyper(body) => match Body::poll_frame(Pin::new(body), cx) {
                Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
                Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(IoError::other(e)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
            Self::Boxed(body) => match Body::poll_frame(Pin::new(body), cx) {
                Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
                Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(IoError::other(e)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
            Self::Observed(body) => match Body::poll_frame(Pin::new(body.as_mut()), cx) {
                Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
                Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(IoError::other(e)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
            Self::Stream(stream) => stream
                .get_mut()
                .as_mut()
                .poll_next(cx)
                .map_ok(|frame| frame.0)
                .map_err(IoError::other),
            Self::Channel(rx) => {
                if !rx.data_rx.is_terminated()
                    && let Some(chunk) = ready!(Pin::new(&mut rx.data_rx).poll_next(cx)?)
                {
                    return Poll::Ready(Some(Ok(Frame::data(chunk))));
                }

                // check trailers after data is terminated
                if rx.trailers_rx.is_terminated() {
                    return Poll::Ready(None);
                }
                match ready!(Pin::new(&mut rx.trailers_rx).poll(cx)) {
                    Ok(t) => Poll::Ready(Some(Ok(Frame::trailers(t)))),
                    Err(_) => Poll::Ready(None),
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::None | Self::Error(_) => true,
            Self::Once(bytes) => bytes.is_empty(),
            Self::Chunks(chunks) => chunks.is_empty(),
            Self::Hyper(body) => body.is_end_stream(),
            Self::Boxed(body) => body.is_end_stream(),
            Self::Observed(body) => body.is_end_stream(),
            Self::Stream(_) | Self::Channel(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::None | Self::Error(_) => SizeHint::with_exact(0),
            Self::Once(bytes) => SizeHint::with_exact(bytes.len() as u64),
            Self::Chunks(chunks) => {
                let size = chunks.iter().map(|bytes| bytes.len() as u64).sum();
                SizeHint::with_exact(size)
            }
            Self::Hyper(recv) => recv.size_hint(),
            Self::Boxed(recv) => recv.size_hint(),
            Self::Observed(recv) => recv.size_hint(),
            Self::Stream(_) | Self::Channel { .. } => SizeHint::default(),
        }
    }
}

impl Stream for ResBody {
    type Item = IoResult<Frame<Bytes>>;

    #[inline]
    fn poll_next(self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Option<Self::Item>> {
        match Body::poll_frame(self, cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(IoError::other(e)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl From<()> for ResBody {
    fn from(_value: ()) -> Self {
        Self::None
    }
}
impl From<Bytes> for ResBody {
    fn from(value: Bytes) -> Self {
        Self::Once(value)
    }
}
impl From<Incoming> for ResBody {
    fn from(value: Incoming) -> Self {
        Self::Hyper(value)
    }
}
impl From<String> for ResBody {
    #[inline]
    fn from(value: String) -> Self {
        Self::Once(value.into())
    }
}

impl From<&'static [u8]> for ResBody {
    fn from(value: &'static [u8]) -> Self {
        Self::Once(Bytes::from_static(value))
    }
}

impl From<&'static str> for ResBody {
    fn from(value: &'static str) -> Self {
        Self::Once(Bytes::from_static(value.as_bytes()))
    }
}

impl From<Vec<u8>> for ResBody {
    fn from(value: Vec<u8>) -> Self {
        Self::Once(value.into())
    }
}

impl<T> From<Box<T>> for ResBody
where
    T: Into<Self>,
{
    fn from(value: Box<T>) -> Self {
        (*value).into()
    }
}

impl Debug for ResBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "ResBody::None"),
            Self::Once(value) => f.debug_tuple("ResBody::Once").field(value).finish(),
            Self::Chunks(value) => f.debug_tuple("ResBody::Chunks").field(value).finish(),
            Self::Hyper(value) => f.debug_tuple("ResBody::Hyper").field(value).finish(),
            Self::Boxed(_) => write!(f, "ResBody::Boxed(_)"),
            Self::Observed(value) => f.debug_tuple("ResBody::Observed").field(value).finish(),
            Self::Stream(_) => write!(f, "ResBody::Stream(_)"),
            Self::Channel { .. } => write!(f, "ResBody::Channel{{..}}"),
            Self::Error(value) => f.debug_tuple("ResBody::Error").field(value).finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use bytes::Bytes;

    use super::*;

    #[test]
    fn test_from_impls() {
        let _: ResBody = ().into();
        let _: ResBody = Bytes::from("abc").into();
        let _: ResBody = String::from("abc").into();
        let _: ResBody = b"abc".as_ref().into();
        let _: ResBody = "abc".into();
        let _: ResBody = vec![1, 2, 3].into();
        let boxed: Box<ResBody> = Box::new(ResBody::None);
        let _: ResBody = boxed.into();
    }

    #[test]
    fn test_take_and_size() {
        let mut b = ResBody::Once(Bytes::from("abc"));
        assert_eq!(b.size(), Some(3));
        let old = b.take();
        assert!(matches!(old, ResBody::Once(_)));
        assert!(b.is_none());
    }

    #[test]
    fn test_debug() {
        let b = ResBody::None;
        let s = format!("{b:?}");
        assert!(s.contains("ResBody::None"));
    }

    #[test]
    fn test_is_end_stream() {
        let b = ResBody::None;
        assert!(b.is_end_stream());
        let b = ResBody::Once(Bytes::new());
        assert!(b.is_end_stream());
        let b = ResBody::Chunks(VecDeque::new());
        assert!(b.is_end_stream());
    }
}
