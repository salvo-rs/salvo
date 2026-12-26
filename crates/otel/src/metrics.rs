use std::time::Instant;

use opentelemetry::metrics::{Histogram, UpDownCounter};
use opentelemetry::{InstrumentationScope, KeyValue, global};
use opentelemetry_semantic_conventions::{SCHEMA_URL, attribute, metric};
use salvo_core::http::headers::{self, HeaderMapExt};
use salvo_core::prelude::*;

use crate::semconv::{self, KnownMethods, OTHER};

/// Bucket boundaries, in seconds, the HTTP semantic conventions recommend for
/// `http.server.request.duration`.
const DURATION_BOUNDARIES: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// Byte-oriented defaults from 1 KiB to 64 MiB. The HTTP conventions do not
/// prescribe body-size boundaries; SDK views can override these defaults.
const BODY_SIZE_BOUNDARIES: &[f64] = &[
    1_024.0,
    4_096.0,
    16_384.0,
    65_536.0,
    262_144.0,
    1_048_576.0,
    4_194_304.0,
    16_777_216.0,
    67_108_864.0,
];

/// Middleware recording the HTTP server metrics defined by the OpenTelemetry
/// [HTTP semantic conventions].
///
/// # Instruments
///
/// | Name | Instrument | Unit |
/// |------|------------|------|
/// | `http.server.request.duration` | histogram | `s` |
/// | `http.server.active_requests` | up-down counter | `{request}` |
/// | `http.server.request.body.size` | histogram | `By` |
/// | `http.server.response.body.size` | histogram | `By` |
///
/// There is deliberately no request or error counter: the duration histogram
/// already carries the request count (a Prometheus exporter renders it as
/// `http_server_request_duration_seconds_count`), and failures are selected by
/// filtering on `error.type` or `http.response.status_code`.
///
/// # Attributes
///
/// `http.server.active_requests` carries `http.request.method` and `url.scheme`.
/// The other three carry, additionally, `network.protocol.version`,
/// `http.response.status_code`, `http.route` when a route matched, and
/// `error.type` when the response status is a server error.
///
/// Every attribute is drawn from a bounded set, so the number of time series
/// stays proportional to the number of routes rather than growing with traffic.
/// In particular the request target is reported as the matched route template
/// (`/users/{id}`) rather than the requested URI, and the two values a client
/// can otherwise choose — the request method and, through an absolute-form
/// request target, the scheme — collapse to `_OTHER` when they fall outside the
/// known set. See [`Metrics::with_known_methods`].
///
/// [HTTP semantic conventions]: https://opentelemetry.io/docs/specs/semconv/http/http-metrics/
///
/// # Route attribute
///
/// `http.route` requires the `matched-path` feature, which is enabled by
/// default. Through the `salvo` crate, enable its own `matched-path` feature
/// (also on by default) to turn this one on.
///
/// A request that matched no route carries no `http.route`, as the conventions
/// ask, rather than one built from the path it asked for. A goal mounted at the
/// router root is reported as `/`, which salvo itself does not distinguish from
/// an unmatched request — both leave the matched path empty — so the two are
/// told apart by whether the service had already answered the request when the
/// middleware was entered.
///
/// # Body sizes
///
/// The body size histograms only record a measurement when the size is known
/// before the response is written: `http.server.request.body.size` comes from
/// the request's `Content-Length`, and `http.server.response.body.size` from a
/// buffered response body, including bodies produced by catchers. Streamed
/// bodies and `HEAD` responses are skipped rather than recorded as zero.
/// Measurements finish after Service finalizes the response, before network
/// transmission; they do not measure streaming or transport completion.
///
/// # Example
///
/// ```ignore
/// use salvo_core::prelude::*;
/// use salvo_otel::Metrics;
///
/// let service = Service::new(Router::new().get(handler)).hoop(Metrics::new());
/// ```
#[derive(Debug)]
pub struct Metrics {
    duration: Histogram<f64>,
    active_requests: UpDownCounter<i64>,
    request_body_size: Histogram<u64>,
    response_body_size: Histogram<u64>,
    known_methods: Option<KnownMethods>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    /// Creates `Metrics` middleware, registering its instruments on the global
    /// meter provider.
    ///
    /// The instruments bind to whichever provider is installed at this moment,
    /// so call [`global::set_meter_provider`] first. Built before the
    /// application's provider is installed, the middleware binds to the no-op
    /// provider and records nothing.
    #[must_use]
    pub fn new() -> Self {
        let scope = InstrumentationScope::builder(env!("CARGO_PKG_NAME"))
            .with_version(env!("CARGO_PKG_VERSION"))
            .with_schema_url(SCHEMA_URL)
            .build();
        let meter = global::meter_with_scope(scope);
        Self {
            duration: meter
                .f64_histogram(metric::HTTP_SERVER_REQUEST_DURATION)
                .with_unit("s")
                .with_description("Duration of HTTP server requests.")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
            active_requests: meter
                .i64_up_down_counter(metric::HTTP_SERVER_ACTIVE_REQUESTS)
                .with_unit("{request}")
                .with_description("Number of active HTTP server requests.")
                .build(),
            request_body_size: meter
                .u64_histogram(metric::HTTP_SERVER_REQUEST_BODY_SIZE)
                .with_unit("By")
                .with_description("Size of HTTP server request bodies.")
                .with_boundaries(BODY_SIZE_BOUNDARIES.to_vec())
                .build(),
            response_body_size: meter
                .u64_histogram(metric::HTTP_SERVER_RESPONSE_BODY_SIZE)
                .with_unit("By")
                .with_description("Size of HTTP server response bodies.")
                .with_boundaries(BODY_SIZE_BOUNDARIES.to_vec())
                .build(),
            known_methods: None,
        }
    }

    /// Replaces the set of methods reported verbatim in `http.request.method`.
    ///
    /// By default only the methods RFC 9110 defines, plus `PATCH` from RFC 5789,
    /// are reported as themselves; any other method becomes `_OTHER` so a client
    /// cannot create a time series per made-up method name. An application that
    /// serves further methods — WebDAV's `PROPFIND`, say — can list them here.
    ///
    /// The set replaces the default rather than extending it, matching how the
    /// conventions define `OTEL_INSTRUMENTATION_HTTP_KNOWN_METHODS`, so include
    /// every method that should be reported verbatim. Names are matched
    /// case-sensitively.
    ///
    /// ```ignore
    /// use salvo_otel::Metrics;
    ///
    /// let metrics = Metrics::new().with_known_methods(["GET", "POST", "PROPFIND"]);
    /// ```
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

/// Keeps `http.server.active_requests` balanced.
///
/// The decrement happens on drop so it also runs when the request future is
/// cancelled — a client disconnect or a timeout drops the future mid-await, and
/// decrementing only after `call_next` returned would leak the increment and
/// leave the gauge drifting upwards for the life of the process.
struct ActiveRequestGuard {
    counter: UpDownCounter<i64>,
    attrs: Vec<KeyValue>,
}

impl ActiveRequestGuard {
    fn new(counter: UpDownCounter<i64>, attrs: Vec<KeyValue>) -> Self {
        counter.add(1, &attrs);
        Self { counter, attrs }
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.counter.add(-1, &self.attrs);
    }
}

#[async_trait]
impl Handler for Metrics {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        let method = KeyValue::new(
            attribute::HTTP_REQUEST_METHOD,
            semconv::known_method_value(req.method(), self.known_methods.as_ref())
                .unwrap_or_else(|| OTHER.into()),
        );
        let scheme = KeyValue::new(
            attribute::URL_SCHEME,
            semconv::bounded_scheme_value(req.scheme()),
        );

        let active = ActiveRequestGuard::new(
            self.active_requests.clone(),
            vec![method.clone(), scheme.clone()],
        );

        let mut labels = Vec::with_capacity(6);
        labels.push(method);
        labels.push(scheme);
        if let Some(version) = semconv::protocol_version(req.version()) {
            labels.push(KeyValue::new(attribute::NETWORK_PROTOCOL_VERSION, version));
        }
        // Read before the body is consumed downstream.
        let request_body_size = req
            .headers()
            .typed_get::<headers::ContentLength>()
            .map(|length| length.0);

        // The service resolves the route, and settles whether there was one at
        // all, before middleware runs — so this has to be read before handing
        // the request on.
        #[cfg(feature = "matched-path")]
        if let Some(route) = semconv::route_value(req, res) {
            labels.push(KeyValue::new(attribute::HTTP_ROUTE, route));
        }

        let started = Instant::now();
        let duration = self.duration.clone();
        let request_sizes = self.request_body_size.clone();
        let response_sizes = self.response_body_size.clone();
        let request_method = req.method().clone();
        let observe = move |res: &Response| {
            // Own the guard until finalization, or until the Service is dropped.
            let _active = active;
            let status = res.status_code.unwrap_or(StatusCode::OK);
            labels.push(KeyValue::new(
                attribute::HTTP_RESPONSE_STATUS_CODE,
                i64::from(status.as_u16()),
            ));
            if status.is_server_error() {
                labels.push(KeyValue::new(
                    attribute::ERROR_TYPE,
                    status.as_str().to_owned(),
                ));
            }
            duration.record(started.elapsed().as_secs_f64(), &labels);
            if let Some(size) = request_body_size {
                request_sizes.record(size, &labels);
            }
            if let Some(size) = semconv::final_body_size(&request_method, res, status) {
                response_sizes.record(size, &labels);
            }
        };
        // Register before entering downstream code: an outer timeout or panic
        // catcher may drop this middleware's future and still return a response.
        let fallback = req.try_on_response(observe).err();
        ctrl.call_next(req, depot, res).await;
        if let Some(observe) = fallback {
            observe(res);
        }
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::test::{ResponseExt, TestClient};

    use super::*;

    #[tokio::test]
    async fn test_metrics_default() {
        let metrics = Metrics::default();
        assert!(format!("{metrics:?}").contains("Metrics"));
    }

    #[handler]
    async fn hello() -> &'static str {
        "Hello"
    }

    #[tokio::test]
    async fn test_metrics_handle() {
        let metrics = Metrics::default();

        let router = Router::new().hoop(metrics).goal(hello);
        let service = Service::new(router);

        let content = TestClient::get("http://127.0.0.1:8698")
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert_eq!(content, "Hello");
    }

    #[tokio::test]
    async fn test_metrics_handle_error() {
        #[handler]
        async fn boom() -> Result<(), StatusError> {
            Err(StatusError::internal_server_error())
        }

        let router = Router::new().hoop(Metrics::new()).goal(boom);
        let service = Service::new(router);

        let res = TestClient::get("http://127.0.0.1:8698")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[tokio::test]
    async fn test_metrics_with_known_methods() {
        let metrics = Metrics::new().with_known_methods(["GET", "PROPFIND"]);
        assert!(metrics.known_methods.is_some());

        let router = Router::new().hoop(metrics).goal(hello);
        let service = Service::new(router);

        let content = TestClient::get("http://127.0.0.1:8698")
            .send(&service)
            .await
            .take_string()
            .await
            .unwrap();
        assert_eq!(content, "Hello");
    }
}
