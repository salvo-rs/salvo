//! Compress the body of a response.
use std::collections::VecDeque;
use std::future::Future;
use std::io::{Error as IoError, Result as IoResult};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use futures_util::stream::{BoxStream, Stream};
use salvo_core::BoxedError;
use salvo_core::http::body::{Body, BytesFrame, HyperBody, ResBody};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, spawn_blocking};

use super::{CompressionAlgo, CompressionLevel, Encoder};

// Keep small chunks at the default/fastest level on the async task. Explicit
// compression levels can be expensive even for small inputs.
const MAX_CHUNK_SIZE_ENCODE_IN_PLACE: usize = 16 * 1024;

type Encoded = (Option<Encoder>, Bytes);
type EncodingFuture = Pin<Box<dyn Future<Output = IoResult<Encoded>> + Send>>;

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        // Dropping a JoinHandle alone detaches its task. Abort queued work
        // when the response is no longer needed; a blocking task that has
        // already started keeps its semaphore permit until it finishes.
        self.0.abort();
    }
}

fn default_blocking_capacity() -> Arc<Semaphore> {
    static CAPACITY: OnceLock<Arc<Semaphore>> = OnceLock::new();
    CAPACITY
        .get_or_init(|| {
            let permits = std::thread::available_parallelism()
                .map_or(2, |n| n.get().saturating_mul(2).clamp(2, 64));
            Arc::new(Semaphore::new(permits))
        })
        .clone()
}

fn spawn_bounded_encoding(
    capacity: Arc<Semaphore>,
    work: impl FnOnce() -> IoResult<Encoded> + Send + 'static,
) -> EncodingFuture {
    if let Ok(permit) = capacity.clone().try_acquire_owned() {
        let mut task = AbortOnDrop(spawn_blocking(move || {
            let _permit = permit;
            work()
        }));
        return Box::pin(async move {
            (&mut task.0)
                .await
                .map_err(|e| IoError::other(format!("blocking compression task failed: {e}")))?
        });
    }
    Box::pin(async move {
        let permit = capacity
            .acquire_owned()
            .await
            .map_err(|e| IoError::other(format!("compression semaphore closed: {e}")))?;
        let mut task = AbortOnDrop(spawn_blocking(move || {
            let _permit = permit;
            work()
        }));
        (&mut task.0)
            .await
            .map_err(|e| IoError::other(format!("blocking compression task failed: {e}")))?
    })
}

pub(super) struct EncodeStream<B> {
    encoder: Option<Encoder>,
    body: B,
    eof: bool,
    always_offload: bool,
    offload_finish: bool,
    capacity: Arc<Semaphore>,
    trailers: Option<BytesFrame>,
    pending_frame: Option<BytesFrame>,
    input_finished: bool,
    encoding: Option<EncodingFuture>,
}

impl<B> EncodeStream<B> {
    #[cfg(test)]
    #[allow(unused_variables)]
    pub(super) fn new(algo: CompressionAlgo, level: CompressionLevel, body: B) -> Self {
        Self::with_size_hint(algo, level, body, None)
    }

    #[allow(unused_variables)]
    pub(super) fn with_size_hint(
        algo: CompressionAlgo,
        level: CompressionLevel,
        body: B,
        size_hint: Option<u64>,
    ) -> Self {
        Self::with_capacity_and_size_hint(algo, level, body, default_blocking_capacity(), size_hint)
    }

    #[allow(unreachable_code, unused_variables)]
    pub(super) fn with_capacity_and_size_hint(
        algo: CompressionAlgo,
        level: CompressionLevel,
        body: B,
        capacity: Arc<Semaphore>,
        size_hint: Option<u64>,
    ) -> Self {
        let always_offload = matches!(
            level,
            CompressionLevel::Minsize | CompressionLevel::Precise(_)
        );
        Self {
            body,
            eof: false,
            always_offload,
            offload_finish: always_offload,
            capacity,
            trailers: None,
            pending_frame: None,
            input_finished: false,
            encoding: None,
            encoder: Some(Encoder::with_size_hint(algo, level, size_hint)),
        }
    }

    #[cfg(test)]
    fn write_chunk(&mut self, chunk: Bytes) -> IoResult<Option<Bytes>> {
        let len = chunk.len();
        self.write_chunks(smallvec::SmallVec::from([chunk]), len)
    }

    fn write_chunks(
        &mut self,
        pieces: smallvec::SmallVec<Bytes, 16>,
        total_len: usize,
    ) -> IoResult<Option<Bytes>> {
        let Some(mut encoder) = self.encoder.take() else {
            return Err(IoError::other("compression encoder is unavailable"));
        };
        let input_complete = self.input_finished && self.pending_frame.is_none();
        let offload_chunk = self.always_offload
            || total_len >= MAX_CHUNK_SIZE_ENCODE_IN_PLACE
            || (input_complete && self.offload_finish);
        self.offload_finish |= offload_chunk;
        if offload_chunk {
            let final_chunk = input_complete;
            self.encoding = Some(spawn_bounded_encoding(self.capacity.clone(), move || {
                for piece in &pieces {
                    encoder.write(piece)?;
                }
                if final_chunk {
                    return Ok((None, encoder.finish()?));
                }
                // Flushing may perform most of the compression work (especially
                // for Brotli), so keep it in the blocking task with write().
                let chunk = encoder.take()?;
                Ok((Some(encoder), chunk))
            }));
            Ok(None)
        } else {
            for piece in &pieces {
                encoder.write(piece)?;
            }
            if input_complete {
                self.eof = true;
                return encoder.finish().map(Some);
            }
            let chunk = encoder.take()?;
            self.encoder = Some(encoder);
            Ok(Some(chunk))
        }
    }

    fn finish_encoding(&mut self) -> IoResult<Option<Bytes>> {
        let Some(encoder) = self.encoder.take() else {
            return Err(IoError::other("compression encoder is unavailable"));
        };
        if self.offload_finish {
            self.encoding = Some(spawn_bounded_encoding(self.capacity.clone(), move || {
                Ok((None, encoder.finish()?))
            }));
            Ok(None)
        } else {
            self.eof = true;
            encoder.finish().map(Some)
        }
    }

    fn fail(&mut self, error: IoError) -> Poll<Option<IoResult<BytesFrame>>> {
        self.eof = true;
        self.encoder = None;
        self.encoding = None;
        self.trailers = None;
        self.pending_frame = None;
        Poll::Ready(Some(Err(error)))
    }
}
impl EncodeStream<BoxStream<'static, Result<Bytes, BoxedError>>> {
    #[inline]
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<IoResult<BytesFrame>>> {
        Stream::poll_next(Pin::new(&mut self.body), cx)
            .map_ok(BytesFrame::data)
            .map_err(IoError::other)
    }
}
impl EncodeStream<BoxStream<'static, Result<BytesFrame, BoxedError>>> {
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<IoResult<BytesFrame>>> {
        Stream::poll_next(Pin::new(&mut self.body), cx).map_err(IoError::other)
    }
}
impl EncodeStream<HyperBody> {
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<IoResult<BytesFrame>>> {
        Body::poll_frame(Pin::new(&mut self.body), cx)
            .map_ok(BytesFrame)
            .map_err(IoError::other)
    }
}
impl EncodeStream<ResBody> {
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<IoResult<BytesFrame>>> {
        Body::poll_frame(Pin::new(&mut self.body), cx).map_ok(BytesFrame)
    }
}
impl EncodeStream<Option<Bytes>> {
    fn poll_chunk(&mut self, _cx: &mut Context<'_>) -> Poll<Option<IoResult<BytesFrame>>> {
        // A buffered response has no further frames or trailers. Finish in
        // the same blocking job without a separate intermediate flush.
        self.input_finished = true;
        Poll::Ready(self.body.take().map(|chunk| Ok(BytesFrame::data(chunk))))
    }
}
impl EncodeStream<VecDeque<Bytes>> {
    fn poll_chunk(&mut self, _cx: &mut Context<'_>) -> Poll<Option<IoResult<BytesFrame>>> {
        let next = self
            .body
            .pop_front()
            .map(|chunk| Ok(BytesFrame::data(chunk)));
        if self.body.is_empty() {
            self.input_finished = true;
        }
        Poll::Ready(next)
    }
}

macro_rules! impl_stream {
    ($name:ty) => {
        impl Stream for EncodeStream<$name> {
            type Item = IoResult<BytesFrame>;
            fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                let this = self.get_mut();
                loop {
                    if this.eof {
                        return Poll::Ready(this.trailers.take().map(Ok));
                    }
                    if let Some(encoding) = &mut this.encoding {
                        let result = ready!(encoding.as_mut().poll(cx));
                        // Never poll a completed encoding future again, including on error.
                        this.encoding = None;
                        let (encoder, chunk) = match result {
                            Ok(encoded) => encoded,
                            Err(error) => return this.fail(error),
                        };
                        this.eof = encoder.is_none();
                        this.encoder = encoder;
                        if !chunk.is_empty() {
                            return Poll::Ready(Some(Ok(BytesFrame::data(chunk))));
                        }
                        continue;
                    }
                    let next = if let Some(frame) = this.pending_frame.take() {
                        Some(Ok(frame))
                    } else if this.input_finished {
                        None
                    } else {
                        match ready!(this.poll_chunk(cx)) {
                            Some(item) => Some(item),
                            None => {
                                this.input_finished = true;
                                None
                            }
                        }
                    };
                    let result = match next {
                        Some(Ok(frame)) => match frame.into_data() {
                            Ok(chunk) => {
                                // Combine only frames already ready in this poll.
                                // Flush immediately on Pending to retain SSE latency;
                                // bound lookahead for backpressure and write pieces
                                // sequentially without allocating a joined Vec<u8>.
                                let mut length = chunk.len();
                                let mut pieces = smallvec::SmallVec::<Bytes, 16>::new();
                                pieces.push(chunk);
                                if !this.input_finished && length < MAX_CHUNK_SIZE_ENCODE_IN_PLACE {
                                    for _ in 1..16 {
                                        if length >= MAX_CHUNK_SIZE_ENCODE_IN_PLACE
                                            || this.input_finished
                                        {
                                            break;
                                        }
                                        match this.poll_chunk(cx) {
                                            Poll::Ready(Some(Ok(frame))) => match frame.into_data()
                                            {
                                                Ok(data)
                                                    if data.len()
                                                        <= MAX_CHUNK_SIZE_ENCODE_IN_PLACE
                                                            - length =>
                                                {
                                                    length += data.len();
                                                    pieces.push(data);
                                                }
                                                Ok(data) => {
                                                    this.pending_frame =
                                                        Some(BytesFrame::data(data));
                                                    break;
                                                }
                                                Err(frame) => {
                                                    this.pending_frame = Some(frame);
                                                    break;
                                                }
                                            },
                                            Poll::Ready(Some(Err(error))) => {
                                                return this.fail(error);
                                            }
                                            Poll::Ready(None) => {
                                                this.input_finished = true;
                                                break;
                                            }
                                            Poll::Pending => break,
                                        }
                                    }
                                }
                                this.write_chunks(pieces, length)
                            }
                            Err(mut trailers) => {
                                // Emit the final compressed bytes before forwarding trailers.
                                // Drain the inner body to `None` before finishing so wrappers
                                // such as `ObservedBody` observe clean end-of-stream (`Complete`)
                                // rather than an unpolled drop, and post-trailer errors propagate.
                                if let Some(headers) = trailers.0.trailers_mut() {
                                    super::strip_digests(headers);
                                }
                                if let Some(dst) = this
                                    .trailers
                                    .as_mut()
                                    .and_then(|existing| existing.0.trailers_mut())
                                {
                                    if let Ok(src) = trailers.0.into_trailers() {
                                        dst.extend(src);
                                    }
                                } else {
                                    this.trailers = Some(trailers);
                                }
                                if this.input_finished {
                                    this.finish_encoding()
                                } else {
                                    Ok(None)
                                }
                            }
                        },
                        Some(Err(error)) => return this.fail(error),
                        None => this.finish_encoding(),
                    };
                    match result {
                        Ok(Some(chunk)) if !chunk.is_empty() => {
                            return Poll::Ready(Some(Ok(BytesFrame::data(chunk))));
                        }
                        Ok(_) => {}
                        Err(error) => return this.fail(error),
                    }
                }
            }
        }
    };
}
impl_stream!(BoxStream<'static, Result<Bytes, BoxedError>>);
impl_stream!(BoxStream<'static, Result<BytesFrame, BoxedError>>);
impl_stream!(HyperBody);
impl_stream!(ResBody);
impl_stream!(Option<Bytes>);
impl_stream!(VecDeque<Bytes>);
#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(feature = "gzip")]
    use flate2::read::GzDecoder;
    use futures_util::stream::StreamExt;

    use super::*;

    fn algorithms() -> Vec<CompressionAlgo> {
        vec![
            #[cfg(feature = "brotli")]
            CompressionAlgo::Brotli,
            #[cfg(feature = "gzip")]
            CompressionAlgo::Gzip,
            #[cfg(feature = "deflate")]
            CompressionAlgo::Deflate,
            #[cfg(feature = "zstd")]
            CompressionAlgo::Zstd,
        ]
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn ready_fragments_coalesce_without_losing_trailers_or_payload() {
        use salvo_core::http::HeaderMap;
        use salvo_core::http::body::Frame;
        let mut trailers = HeaderMap::new();
        trailers.insert("content-digest", "obsolete".parse().unwrap());
        trailers.insert("repr-digest", "obsolete".parse().unwrap());
        trailers.insert("x-complete", "yes".parse().unwrap());
        let mut frames: Vec<_> = (0..64).map(|_| Ok(BytesFrame::data("fragment"))).collect();
        frames.push(Ok(BytesFrame(Frame::trailers(trailers))));
        let body: BoxStream<'static, Result<BytesFrame, BoxedError>> =
            futures_util::stream::iter(frames).boxed();
        let mut stream = EncodeStream::new(CompressionAlgo::Gzip, CompressionLevel::Default, body);
        let mut encoded = Vec::new();
        let mut count = 0;
        while let Some(frame) = stream.next().await {
            match frame.unwrap().into_data() {
                Ok(data) => {
                    count += 1;
                    encoded.extend_from_slice(&data);
                }
                Err(frame) => {
                    let trailers = frame.into_trailers().unwrap();
                    assert!(!trailers.contains_key("content-digest"));
                    assert!(!trailers.contains_key("repr-digest"));
                    assert_eq!(trailers["x-complete"], "yes");
                }
            }
        }
        assert!(
            count < 16,
            "ready fragments must not require one flush per fragment"
        );
        assert_eq!(
            decode(CompressionAlgo::Gzip, &encoded),
            b"fragment".repeat(64)
        );
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn a_pending_source_flushes_an_available_small_event_immediately() {
        let mut first = true;
        let body: BoxStream<'static, Result<BytesFrame, BoxedError>> =
            futures_util::stream::poll_fn(move |_| {
                if first {
                    first = false;
                    Poll::Ready(Some(Ok(BytesFrame::data("data: event\n\n"))))
                } else {
                    Poll::Pending
                }
            })
            .boxed();
        let mut stream = EncodeStream::new(CompressionAlgo::Gzip, CompressionLevel::Default, body);
        let data = tokio::time::timeout(std::time::Duration::from_millis(100), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!data.into_data().unwrap().is_empty());
    }

    fn decode(algo: CompressionAlgo, compressed: &[u8]) -> Vec<u8> {
        let mut decoded = Vec::new();
        match algo {
            #[cfg(feature = "brotli")]
            CompressionAlgo::Brotli => {
                brotli::Decompressor::new(compressed, 4096)
                    .read_to_end(&mut decoded)
                    .unwrap();
            }
            #[cfg(feature = "gzip")]
            CompressionAlgo::Gzip => {
                GzDecoder::new(compressed)
                    .read_to_end(&mut decoded)
                    .unwrap();
            }
            #[cfg(feature = "deflate")]
            CompressionAlgo::Deflate => {
                flate2::read::ZlibDecoder::new(compressed)
                    .read_to_end(&mut decoded)
                    .unwrap();
            }
            #[cfg(feature = "zstd")]
            CompressionAlgo::Zstd => {
                decoded = zstd::stream::decode_all(compressed).unwrap();
            }
        }
        decoded
    }

    #[tokio::test]
    async fn one_large_buffer_finishes_in_the_first_job() {
        for algo in algorithms() {
            let input = Bytes::from(vec![b'a'; MAX_CHUNK_SIZE_ENCODE_IN_PLACE]);
            let mut stream =
                EncodeStream::new(algo, CompressionLevel::Default, Some(input.clone()));
            let frame = stream.next().await.unwrap().unwrap().into_data().unwrap();
            assert!(stream.eof);
            assert_eq!(decode(algo, &frame), input);
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn trailers_follow_a_complete_compressed_body() {
        use salvo_core::http::HeaderMap;
        use salvo_core::http::body::Frame;

        for algo in algorithms() {
            // Cover inline encoding, blocking encoding/finalization, and no data.
            for length in [0, 5, 32 * 1024] {
                let input = Bytes::from(vec![b'a'; length]);
                let mut trailers = HeaderMap::new();
                trailers.insert("x-checksum", "complete".parse().unwrap());
                let mut frames = Vec::new();
                if length > 0 {
                    frames.push(Ok(BytesFrame::data(input.clone())));
                }
                frames.push(Ok(BytesFrame(Frame::trailers(trailers.clone()))));
                let body: BoxStream<'static, Result<BytesFrame, BoxedError>> =
                    futures_util::stream::iter(frames).boxed();
                let mut stream = EncodeStream::new(algo, CompressionLevel::Default, body);
                let mut compressed = Vec::new();
                let mut received_trailers = None;
                while let Some(frame) = stream.next().await {
                    match frame.unwrap().into_data() {
                        Ok(chunk) => {
                            assert!(received_trailers.is_none(), "data followed trailers");
                            compressed.extend_from_slice(&chunk);
                        }
                        Err(frame) => {
                            assert!(received_trailers.is_none(), "duplicate trailers");
                            received_trailers = Some(frame.into_trailers().unwrap());
                        }
                    }
                }
                assert_eq!(decode(algo, &compressed), input);
                assert_eq!(received_trailers, Some(trailers));
                assert!(stream.next().await.is_none());
            }
        }
    }

    #[tokio::test]
    async fn blocking_jobs_include_flush_and_finalization() {
        for algo in algorithms() {
            for (level, length) in [
                (CompressionLevel::Default, 32 * 1024),
                (CompressionLevel::Minsize, 8 * 1024),
                (CompressionLevel::Precise(1), 8 * 1024),
            ] {
                let input = Bytes::from(vec![b'a'; length]);
                let mut stream = EncodeStream::new(algo, level, None::<Bytes>);
                assert!(stream.write_chunk(input.clone()).unwrap().is_none());
                let (encoder, bytes) = stream.encoding.take().unwrap().await.unwrap();
                // The blocking job must return flushed bytes, not leave flush
                // for the async task after joining it.
                assert!(!bytes.is_empty());
                stream.encoder = encoder;
                assert!(stream.finish_encoding().unwrap().is_none());
                let (encoder, tail) = stream.encoding.take().unwrap().await.unwrap();
                assert!(encoder.is_none());
                let mut compressed = bytes.to_vec();
                compressed.extend_from_slice(&tail);
                assert_eq!(decode(algo, &compressed), input);
            }
        }
    }

    #[tokio::test]
    async fn input_error_is_emitted_once_and_stops_polling() {
        for algo in algorithms() {
            let polls = Arc::new(AtomicUsize::new(0));
            let count = polls.clone();
            let body: BoxStream<'static, Result<BytesFrame, BoxedError>> =
                futures_util::stream::poll_fn(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Poll::Ready(Some(Err(IoError::other("source failed").into())))
                })
                .boxed();
            let mut stream = EncodeStream::new(algo, CompressionLevel::Default, body);
            assert_eq!(
                stream.next().await.unwrap().unwrap_err().to_string(),
                "source failed"
            );
            assert!(stream.next().await.is_none());
            assert_eq!(polls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn blocking_task_error_is_emitted_once() {
        for algo in algorithms() {
            let mut stream = EncodeStream::new(algo, CompressionLevel::Default, None::<Bytes>);
            stream.encoding = Some(spawn_bounded_encoding(default_blocking_capacity(), || {
                panic!("compression task failed")
            }));
            assert!(stream.next().await.unwrap().is_err());
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn compressed_stream_keeps_input_backpressure() {
        for algo in algorithms() {
            let polls = Arc::new(AtomicUsize::new(0));
            let count = polls.clone();
            let body: BoxStream<'static, Result<BytesFrame, BoxedError>> =
                futures_util::stream::poll_fn(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Poll::Ready(Some(Ok(BytesFrame::data(vec![b'a'; 32 * 1024]))))
                })
                .boxed();
            let mut stream = EncodeStream::new(algo, CompressionLevel::Default, body);
            assert!(stream.next().await.unwrap().is_ok());
            assert_eq!(polls.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn encode_in_place_threshold_covers_json_chunks() {
        const _: () = assert!(MAX_CHUNK_SIZE_ENCODE_IN_PLACE >= 8 * 1024);
    }

    #[test]
    fn dropping_stream_aborts_queued_compression_work() {
        struct Input {
            dropped: Option<tokio::sync::oneshot::Sender<()>>,
        }

        impl AsRef<[u8]> for Input {
            fn as_ref(&self) -> &[u8] {
                b"queued response body"
            }
        }

        impl Drop for Input {
            fn drop(&mut self) {
                let _ = self.dropped.take().unwrap().send(());
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            for algo in algorithms() {
                let (release, blocked) = std::sync::mpsc::channel();
                let (started, wait_started) = tokio::sync::oneshot::channel();
                let blocker = spawn_blocking(move || {
                    started.send(()).unwrap();
                    // Dropping `release` on assertion failure also unblocks us.
                    let _ = blocked.recv();
                });
                wait_started.await.unwrap();

                let (dropped, wait_dropped) = tokio::sync::oneshot::channel();
                let input = Bytes::from_owner(Input {
                    dropped: Some(dropped),
                });
                let executions = Arc::new(AtomicUsize::new(0));
                let count = executions.clone();
                let mut stream = EncodeStream::new(algo, CompressionLevel::Default, None::<Bytes>);
                // Observe whether the owned task runs without doing unnecessary
                // compression. Both chunk and finalization work use this slot.
                stream.encoding = Some(spawn_bounded_encoding(
                    default_blocking_capacity(),
                    move || {
                        count.fetch_add(1, Ordering::SeqCst);
                        Ok((None, input))
                    },
                ));
                drop(stream);

                release.send(()).unwrap();
                blocker.await.unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), wait_dropped)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(executions.load(Ordering::SeqCst), 0);
            }
        });
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn test_encode_stream_once() {
        let stream = EncodeStream::new(
            CompressionAlgo::Gzip,
            CompressionLevel::Default,
            Some(Bytes::from("hello")),
        );
        let mut compressed = Vec::new();
        let mut stream = Box::pin(stream);
        while let Some(chunk) = stream.next().await {
            compressed.extend_from_slice(&chunk.unwrap().into_data().unwrap());
        }

        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut decompressed = String::new();
        decoder.read_to_string(&mut decompressed).unwrap();
        assert_eq!(decompressed, "hello");
    }

    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn test_encode_stream_empty() {
        let stream = EncodeStream::new(
            CompressionAlgo::Gzip,
            CompressionLevel::Default,
            Some(Bytes::new()),
        );
        let mut compressed = Vec::new();
        let mut stream = Box::pin(stream);
        while let Some(chunk) = stream.next().await {
            compressed.extend_from_slice(&chunk.unwrap().into_data().unwrap());
        }

        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut decompressed = String::new();
        decoder.read_to_string(&mut decompressed).unwrap();
        assert_eq!(decompressed, "");
    }

    #[tokio::test]
    async fn semaphore_bounds_concurrent_blocking_tasks_and_small_chunks_stay_inline() {
        for algo in algorithms() {
            // After a >=16 KiB chunk at Default level, small subsequent chunks must run inline
            // rather than spawning blocking tasks on every small chunk.
            let mut stream = EncodeStream::new(algo, CompressionLevel::Default, None::<Bytes>);
            assert!(
                stream
                    .write_chunk(Bytes::from(vec![b'x'; 32 * 1024]))
                    .unwrap()
                    .is_none()
            );
            let (encoder, _) = stream.encoding.take().unwrap().await.unwrap();
            stream.encoder = encoder;
            let inline = stream
                .write_chunk(Bytes::from_static(b"small tail"))
                .unwrap();
            assert!(inline.is_some());
            assert!(stream.encoding.is_none());

            // With capacity = 1 and that permit held, a second blocking job must wait on the
            // semaphore without spawning onto the blocking pool until the permit is released.
            let capacity = Arc::new(Semaphore::new(1));
            let held = capacity.clone().acquire_owned().await.unwrap();
            let started = Arc::new(AtomicUsize::new(0));
            let started_clone = started.clone();
            let mut task = spawn_bounded_encoding(capacity, move || {
                started_clone.fetch_add(1, Ordering::SeqCst);
                Ok((None, Bytes::from_static(b"done")))
            });
            let waker = std::task::Waker::noop();
            let mut cx = Context::from_waker(waker);
            assert!(task.as_mut().poll(&mut cx).is_pending());
            assert_eq!(started.load(Ordering::SeqCst), 0);
            drop(held);
            let (_, out) = task.await.unwrap();
            assert_eq!(out, Bytes::from_static(b"done"));
            assert_eq!(started.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn vecdeque_chunks_finish_with_last_chunk_without_extra_blocking_job() {
        for algo in algorithms() {
            // Coalesced chunks reaching the offload threshold finish in a single blocking job.
            let half = MAX_CHUNK_SIZE_ENCODE_IN_PLACE / 2;
            let first = Bytes::from(vec![b'a'; half]);
            let second = Bytes::from(vec![b'b'; half]);
            let mut expected = first.to_vec();
            expected.extend_from_slice(&second);
            let mut stream = EncodeStream::with_size_hint(
                algo,
                CompressionLevel::Default,
                VecDeque::from([first, second]),
                Some(expected.len() as u64),
            );
            let frame = stream.next().await.unwrap().unwrap().into_data().unwrap();
            assert!(
                stream.eof,
                "coalesced VecDeque must finalize in the first blocking job"
            );
            assert_eq!(decode(algo, &frame), expected);
            assert!(stream.next().await.is_none());

            // Multi-job large VecDeque finalizes inside the last chunk's blocking job
            // instead of spawning a separate blocking job just for finish().
            let large_a = Bytes::from(vec![b'x'; 20 * 1024]);
            let large_b = Bytes::from(vec![b'y'; 20 * 1024]);
            let mut expected_large = large_a.to_vec();
            expected_large.extend_from_slice(&large_b);
            let mut stream = EncodeStream::with_size_hint(
                algo,
                CompressionLevel::Default,
                VecDeque::from([large_a, large_b]),
                Some(expected_large.len() as u64),
            );
            let mut compressed = stream
                .next()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap()
                .to_vec();
            assert!(!stream.eof);
            let tail = stream.next().await.unwrap().unwrap().into_data().unwrap();
            assert!(
                stream.eof,
                "final VecDeque chunk must finalize in the same blocking job"
            );
            compressed.extend_from_slice(&tail);
            assert_eq!(decode(algo, &compressed), expected_large);
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn pending_lookahead_chunk_is_not_dropped_when_source_finishes() {
        use salvo_core::http::HeaderMap;
        use salvo_core::http::body::Frame;

        for algo in algorithms() {
            for level in [CompressionLevel::Default, CompressionLevel::Minsize] {
                // (a) Two 10 KiB chunks: 10 KiB + 10 KiB > 16 KiB places the final chunk
                // into `pending_frame` after `VecDeque` becomes empty (`input_finished = true`).
                let chunk_a = Bytes::from(vec![b'a'; 10 * 1024]);
                let chunk_b = Bytes::from(vec![b'b'; 10 * 1024]);
                let mut expected_two = chunk_a.to_vec();
                expected_two.extend_from_slice(&chunk_b);
                let mut stream = EncodeStream::with_size_hint(
                    algo,
                    level,
                    VecDeque::from([chunk_a.clone(), chunk_b.clone()]),
                    Some(expected_two.len() as u64),
                );
                let mut compressed = Vec::new();
                while let Some(frame) = stream.next().await {
                    compressed.extend_from_slice(&frame.unwrap().into_data().unwrap());
                }
                let decoded_two = decode(algo, &compressed);
                assert_eq!(decoded_two.len(), 20 * 1024);
                assert_eq!(decoded_two, expected_two);

                // (b) Three chunks [10 KiB, 5 KiB, 10 KiB]: first two coalesce to 15 KiB,
                // third overflows into `pending_frame` while `VecDeque` empties, then flushes
                // and finalizes on the subsequent poll.
                let chunk_mid = Bytes::from(vec![b'c'; 5 * 1024]);
                let chunk_tail = Bytes::from(vec![b'd'; 10 * 1024]);
                let mut expected_three = chunk_a.to_vec();
                expected_three.extend_from_slice(&chunk_mid);
                expected_three.extend_from_slice(&chunk_tail);
                let mut stream = EncodeStream::with_size_hint(
                    algo,
                    level,
                    VecDeque::from([chunk_a.clone(), chunk_mid, chunk_tail]),
                    Some(expected_three.len() as u64),
                );
                let mut compressed = Vec::new();
                while let Some(frame) = stream.next().await {
                    compressed.extend_from_slice(&frame.unwrap().into_data().unwrap());
                }
                let decoded_three = decode(algo, &compressed);
                assert_eq!(decoded_three.len(), 25 * 1024);
                assert_eq!(decoded_three, expected_three);

                // (c) Stream yielding [10 KiB, 10 KiB] followed by HTTP trailers.
                let mut trailers = HeaderMap::new();
                trailers.insert("x-trailer-status", "ok".parse().unwrap());
                let frames: Vec<Result<BytesFrame, BoxedError>> = vec![
                    Ok(BytesFrame::data(chunk_a.clone())),
                    Ok(BytesFrame::data(chunk_b.clone())),
                    Ok(BytesFrame(Frame::trailers(trailers.clone()))),
                ];
                let body: BoxStream<'static, Result<BytesFrame, BoxedError>> =
                    futures_util::stream::iter(frames).boxed();
                let mut stream = EncodeStream::new(algo, level, body);
                let mut compressed = Vec::new();
                let mut received_trailers = None;
                while let Some(frame) = stream.next().await {
                    match frame.unwrap().into_data() {
                        Ok(data) => {
                            assert!(received_trailers.is_none(), "data emitted after trailers");
                            compressed.extend_from_slice(&data);
                        }
                        Err(frame) => {
                            assert!(received_trailers.is_none(), "duplicate trailers");
                            received_trailers = Some(frame.into_trailers().unwrap());
                        }
                    }
                }
                let decoded_stream = decode(algo, &compressed);
                assert_eq!(decoded_stream.len(), 20 * 1024);
                assert_eq!(decoded_stream, expected_two);
                assert_eq!(received_trailers, Some(trailers));
            }
        }
    }
}
