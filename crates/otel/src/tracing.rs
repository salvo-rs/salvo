use std::collections::HashSet;
use std::fmt::{self, Debug, Formatter};
use std::sync::{Arc, Mutex};

use opentelemetry::trace::{FutureExt, Link, Span, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue, global};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_semantic_conventions::attribute;
use salvo_core::http::Method;
use salvo_core::http::body::{Body, BodyObservation, BodyOutcome};
use salvo_core::prelude::*;

use crate::semconv::{self, KnownMethods, OTHER};

/// Span name used in place of the method when the method is not a known one.
const OTHER_METHOD_SPAN_NAME: &str = "HTTP";

/// Middleware creating a server span per request, with the attributes the
/// OpenTelemetry [HTTP semantic conventions] define.
///
/// The span is named `{method} {route}` — `GET /users/{id}` — falling back to
/// the method alone when no route matched, and carries `http.request.method`,
/// `url.path`, `url.scheme`, `http.route`, `server.address`, `server.port`,
/// `client.address`, `client.port`, `network.protocol.version`,
/// `http.response.status_code`, `http.response.body.size` and, for a server
/// error, `error.type`.
///
/// Query strings are omitted by default. Use [`Self::query_fields`] to
/// explicitly allow non-sensitive query fields in `url.query`. The full URL
/// is never recorded.
///
/// `http.route` requires the `matched-path` feature, which is enabled by
/// default. Through the `salvo` crate, enable its own `matched-path` feature
/// (also on by default) to turn this one on. A request that matched no route
/// carries no `http.route` and is named for its method alone.
///
/// Response attributes and the span end are recorded after Service finishes
/// middleware and catchers for buffered responses, and deferred until body
/// production completes (or drops) for streaming responses, recording the
/// yielded byte count in `http.response.body.size`.
///
/// [HTTP semantic conventions]: https://opentelemetry.io/docs/specs/semconv/http/http-spans/
pub struct Tracing<T> {
    tracer: T,
    known_methods: Option<KnownMethods>,
    query_fields: HashSet<String>,
    public_endpoint: bool,
    discard_remote_context: bool,
}

impl<T> Tracing<T> {
    /// Create `Tracing` middleware with `tracer`.
    pub fn new(tracer: T) -> Self {
        Self {
            tracer,
            known_methods: None,
            query_fields: HashSet::new(),
            public_endpoint: false,
            discard_remote_context: false,
        }
    }

    /// Create `Tracing` middleware hardened for internet-facing public endpoints.
    ///
    /// Enables both [`Self::public_endpoint`]`(true)` (attaching untrusted `traceparent`
    /// contexts only as span [`Link`]s on a fresh root trace) and
    /// [`Self::discard_remote_context`]`(true)` (preventing untrusted remote `Baggage` or
    /// custom propagator entries from leaking into `Context::current()` or downstream RPCs).
    #[must_use]
    pub fn public(tracer: T) -> Self {
        Self::new(tracer)
            .public_endpoint(true)
            .discard_remote_context(true)
    }

    /// Configures whether this server faces untrusted public clients.
    ///
    /// When enabled (`true`), extracted remote `traceparent` contexts are attached as
    /// span [`Link`]s on a fresh root server span instead of becoming its parent, so
    /// untrusted callers cannot force `ParentBased` sampling (`sampled=1`) or inject spans
    /// into internal traces. Non-span propagator entries (such as W3C `Baggage`) are still
    /// retained unless [`Self::discard_remote_context`]`(true)` (or [`Self::public`]) is used.
    /// Disabled (`false`) by default.
    #[must_use]
    pub fn public_endpoint(mut self, public_endpoint: bool) -> Self {
        self.public_endpoint = public_endpoint;
        self
    }

    /// Configures whether non-span propagator context entries (such as W3C `Baggage`)
    /// extracted from incoming request headers are discarded instead of propagated into
    /// downstream handlers via `Context::current()`.
    ///
    /// Enable this on public-facing gateways or services when a global
    /// `BaggagePropagator` is installed so external callers cannot inject untrusted
    /// baggage keys into internal downstream requests. Disabled (`false`) by default.
    #[must_use]
    pub fn discard_remote_context(mut self, discard: bool) -> Self {
        self.discard_remote_context = discard;
        self
    }

    /// Records only these non-sensitive query fields in `url.query`.
    ///
    /// Query strings are omitted by default. This replaces the previous allowlist;
    /// an empty list disables query recording. Names are matched case-sensitively
    /// after percent decoding and converting `+` to a space. Unlisted fields are
    /// omitted entirely, and repeated listed fields retain their order and encoding.
    /// The signature fields `sig`, `Signature`, `AWSAccessKeyId`, and
    /// `X-Goog-Signature` remain redacted even if explicitly listed.
    ///
    /// Only list fields whose values are safe to export. For example, use
    /// `.query_fields(["page", "sort"])`; never list tokens, passwords,
    /// OAuth authorization codes, or application-specific credentials.
    #[must_use]
    pub fn query_fields<I, S>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.query_fields = fields
            .into_iter()
            .map(|field| field.as_ref().to_owned())
            .collect();
        self
    }

    /// Replaces the set of methods reported verbatim in `http.request.method`.
    ///
    /// By default only the methods RFC 9110 defines, plus `PATCH` from RFC 5789,
    /// are reported as themselves; any other method becomes `_OTHER`, with the
    /// value the client sent recorded in `http.request.method_original`. An
    /// application that serves further methods — WebDAV's `PROPFIND`, say — can
    /// list them here.
    ///
    /// The set replaces the default rather than extending it, so include every
    /// method that should be reported verbatim. Names are matched
    /// case-sensitively.
    #[must_use]
    pub fn with_known_methods<I, S>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.known_methods = Some(semconv::known_methods(methods));
        self
    }
}

impl<T> Debug for Tracing<T>
where
    T: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tracing")
            .field("tracer", &self.tracer)
            .finish_non_exhaustive()
    }
}

struct TracingFinishState {
    awaiting_stream: bool,
    finalized_status: Option<StatusCode>,
    early_body: Option<BodyObservation>,
    cx: Option<Context>,
}

fn finish_span(cx: &Context, status: StatusCode, body_size: Option<u64>, stream_error: bool) {
    let span = cx.span();
    let failed = status.is_client_error() || status.is_server_error() || stream_error;
    let event = if failed {
        "request.failure"
    } else {
        "request.success"
    };
    span.add_event(event.to_owned(), vec![]);
    span.set_attribute(KeyValue::new(
        attribute::HTTP_RESPONSE_STATUS_CODE,
        i64::from(status.as_u16()),
    ));
    if let Some(size) = body_size {
        span.set_attribute(KeyValue::new(
            attribute::HTTP_RESPONSE_BODY_SIZE,
            size as i64,
        ));
    }
    // Only a server error or stream failure makes a server span an error:
    // a `4xx` is a valid outcome the caller asked for.
    if status.is_server_error() {
        span.set_attribute(KeyValue::new(
            attribute::ERROR_TYPE,
            status.as_str().to_owned(),
        ));
        span.set_status(Status::error(""));
    } else if stream_error {
        span.set_attribute(KeyValue::new(
            attribute::ERROR_TYPE,
            "response_body_error".to_owned(),
        ));
        span.set_status(Status::error(""));
    }
    span.end();
}

#[async_trait]
impl<T> Handler for Tracing<T>
where
    T: Tracer + Sync + Send + 'static,
    T::Span: Send + Sync + 'static,
{
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        let parent_cx = global::get_text_map_propagator(|propagator| {
            // Both crates now use http 1.x. Borrow the original map, including
            // repeated baggage values, without copying unrelated credentials.
            propagator.extract(&HeaderExtractor(req.headers()))
        });

        let mut attributes = Vec::with_capacity(12);

        // A method the instrumentation does not know is reported as `_OTHER`, so
        // it cannot widen the value space of derived metrics; the value sent is
        // kept in `http.request.method_original`.
        let span_method = if let Some(method) =
            semconv::known_method_value(req.method(), self.known_methods.as_ref())
        {
            let span_method = req.method().as_str().to_owned();
            attributes.push(KeyValue::new(attribute::HTTP_REQUEST_METHOD, method));
            span_method
        } else {
            attributes.push(KeyValue::new(attribute::HTTP_REQUEST_METHOD, OTHER));
            attributes.push(KeyValue::new(
                attribute::HTTP_REQUEST_METHOD_ORIGINAL,
                req.method().as_str().to_owned(),
            ));
            OTHER_METHOD_SPAN_NAME.to_owned()
        };

        attributes.push(KeyValue::new(
            attribute::URL_PATH,
            req.uri().path().to_owned(),
        ));
        if !self.query_fields.is_empty()
            && let Some(query) = req.uri().query()
            && let Some(query) = semconv::allowed_query(query, &self.query_fields)
        {
            attributes.push(KeyValue::new(attribute::URL_QUERY, query));
        }
        attributes.push(KeyValue::new(
            attribute::URL_SCHEME,
            semconv::scheme_value(req.scheme()),
        ));

        // The service resolves the route before running middleware, so the span
        // can be named after it.
        #[cfg(feature = "matched-path")]
        let route = semconv::route_value(req, res);
        #[cfg(not(feature = "matched-path"))]
        let route: Option<String> = None;
        let span_name = match &route {
            Some(route) => format!("{span_method} {route}"),
            None => span_method,
        };
        if let Some(route) = route {
            attributes.push(KeyValue::new(attribute::HTTP_ROUTE, route));
        }

        let (server_address, server_port) = semconv::server_address_and_port(req);
        if let Some(address) = server_address {
            attributes.push(KeyValue::new(attribute::SERVER_ADDRESS, address));
        }
        if let Some(port) = server_port {
            attributes.push(KeyValue::new(attribute::SERVER_PORT, i64::from(port)));
        }

        let remote_addr = req.remote_addr();
        if let Some(addr) = remote_addr.ip() {
            attributes.push(KeyValue::new(attribute::CLIENT_ADDRESS, addr.to_string()));
        }
        if let Some(port) = remote_addr.port() {
            attributes.push(KeyValue::new(attribute::CLIENT_PORT, i64::from(port)));
        }
        if let Some(version) = semconv::protocol_version(req.version()) {
            attributes.push(KeyValue::new(attribute::NETWORK_PROTOCOL_VERSION, version));
        }

        let mut builder = self
            .tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Server)
            .with_attributes(attributes);
        let mut span = if self.public_endpoint {
            let remote_span_cx = parent_cx.span().span_context().clone();
            if remote_span_cx.is_valid() {
                builder = builder.with_links(vec![Link::with_context(remote_span_cx)]);
            }
            let root_cx = Context::new();
            builder.start_with_context(&self.tracer, &root_cx)
        } else {
            builder.start_with_context(&self.tracer, &parent_cx)
        };

        span.add_event("request.started".to_owned(), vec![]);

        let cx = if self.discard_remote_context {
            Context::new().with_span(span)
        } else {
            parent_cx.with_span(span)
        };
        let request_method = req.method().clone();
        let finish_state = Arc::new(Mutex::new(TracingFinishState {
            awaiting_stream: false,
            finalized_status: None,
            early_body: None,
            cx: Some(cx.clone()),
        }));
        let state_for_response = Arc::clone(&finish_state);
        let method_for_response = request_method.clone();
        let observe = move |res: &Response| {
            let status = res.status_code.unwrap_or(StatusCode::OK);
            let mut guard = state_for_response
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.awaiting_stream && guard.early_body.is_none() {
                guard.finalized_status = Some(status);
                return;
            }
            if let Some(final_cx) = guard.cx.take() {
                let size = semconv::final_body_size(&method_for_response, res, status);
                drop(guard);
                finish_span(&final_cx, status, size, false);
            }
        };
        let fallback = req.try_on_response(observe).err();
        async move {
            ctrl.call_next(req, depot, res).await;
            if request_method != Method::HEAD
                && !res.body.is_error()
                && res.body.size().is_none()
                && !res.body.is_end_stream()
            {
                {
                    let mut guard = finish_state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.awaiting_stream = true;
                }
                let state_for_stream = Arc::clone(&finish_state);
                res.body = res.take_body().observe(move |obs| {
                    let mut guard = state_for_stream
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(status) = guard.finalized_status {
                        if let Some(final_cx) = guard.cx.take() {
                            drop(guard);
                            finish_span(
                                &final_cx,
                                status,
                                Some(obs.bytes_yielded),
                                obs.outcome == BodyOutcome::Error,
                            );
                        }
                    } else {
                        guard.early_body = Some(obs);
                    }
                });
            }
            if let Some(observe) = fallback {
                observe(res);
            }
        }
        .with_context(cx)
        .await
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::TracerProvider;
    use opentelemetry::trace::noop::NoopTracerProvider;
    use salvo_core::test::{ResponseExt, TestClient};
    use salvo_core::{Depot, FlowCtrl, Request, Response};

    use super::*;

    #[tokio::test]
    async fn test_tracing_handler() {
        let tracer = NoopTracerProvider::new().tracer("test");
        let handler = Tracing::new(tracer);

        let mut req = Request::new();
        let mut depot = Depot::new();
        let mut res = Response::new();
        let mut ctrl = FlowCtrl::new(vec![]);

        handler
            .handle(&mut req, &mut depot, &mut res, &mut ctrl)
            .await;
    }

    #[tokio::test]
    async fn test_tracing_routed_request() {
        #[handler]
        async fn hello() -> &'static str {
            "Hello"
        }

        let tracer = NoopTracerProvider::new().tracer("test");
        let router = Router::new()
            .hoop(Tracing::new(tracer).with_known_methods(["GET"]))
            .push(Router::with_path("users/{id}").goal(hello));
        let service = Service::new(router);

        let content = TestClient::get("http://127.0.0.1:8698/users/42?sig=secret")
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert_eq!(content, "Hello");
    }

    #[test]
    fn test_tracing_debug() {
        let tracer = NoopTracerProvider::new().tracer("test");
        let handler = Tracing::new(tracer);
        assert!(format!("{handler:?}").contains("Tracing"));
    }

    #[tokio::test]
    async fn public_preset_discards_untrusted_remote_baggage() {
        use opentelemetry::baggage::BaggageExt as _;
        use opentelemetry::propagation::TextMapCompositePropagator;
        use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};

        opentelemetry::global::set_text_map_propagator(TextMapCompositePropagator::new(vec![
            Box::new(TraceContextPropagator::new()),
            Box::new(BaggagePropagator::new()),
        ]));

        #[handler]
        async fn inspect_baggage() -> String {
            Context::current()
                .baggage()
                .get("tenant")
                .map(|v| v.as_str().to_owned())
                .unwrap_or_else(|| "isolated".to_owned())
        }

        let tracer = NoopTracerProvider::new().tracer("test");
        let public_service = Service::new(
            Router::new()
                .hoop(Tracing::public(tracer))
                .get(inspect_baggage),
        );
        let body = TestClient::get("http://127.0.0.1:8698/")
            .add_header("baggage", "tenant=spoofed-admin", true)
            .add_header(
                "traceparent",
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                true,
            )
            .send(&public_service)
            .await
            .take_string()
            .await
            .unwrap();
        assert_eq!(body, "isolated");
    }
}
