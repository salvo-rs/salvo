//! Verify that propagator-extracted context entries (such as W3C Baggage or
//! custom tenant metadata) survive `Tracing` span attachment and remain
//! accessible in downstream handlers via `Context::current()`.

use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use opentelemetry::trace::{TraceContextExt, TracerProvider as _};
use opentelemetry::{Context, global};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SimpleSpanProcessor};
use salvo_core::prelude::*;
use salvo_core::test::{ResponseExt, TestClient};
use salvo_otel::Tracing;

#[derive(Clone, Debug, PartialEq, Eq)]
struct PropagatedBaggage(String);

#[derive(Debug)]
struct CompositeTestPropagator {
    trace: TraceContextPropagator,
}

impl TextMapPropagator for CompositeTestPropagator {
    fn inject_context(&self, cx: &Context, injector: &mut dyn Injector) {
        self.trace.inject_context(cx, injector);
        if let Some(baggage) = cx.get::<PropagatedBaggage>() {
            injector.set("baggage", baggage.0.clone());
        }
    }

    fn extract_with_context(&self, cx: &Context, extractor: &dyn Extractor) -> Context {
        let cx = self.trace.extract_with_context(cx, extractor);
        match extractor.get("baggage") {
            Some(value) => cx.with_value(PropagatedBaggage(value.to_owned())),
            None => cx,
        }
    }

    fn fields(&self) -> opentelemetry::propagation::text_map_propagator::FieldIter<'_> {
        self.trace.fields()
    }
}

#[handler]
async fn inspect_context() -> String {
    let cx = Context::current();
    let has_active_span = cx.span().span_context().is_valid();
    let baggage = cx
        .get::<PropagatedBaggage>()
        .map(|b| b.0.as_str())
        .unwrap_or("missing");
    format!("span={has_active_span};baggage={baggage}")
}

#[tokio::test]
async fn downstream_handlers_observe_extracted_propagator_context_and_parent_span() {
    global::set_text_map_propagator(CompositeTestPropagator {
        trace: TraceContextPropagator::new(),
    });

    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_span_processor(SimpleSpanProcessor::new(exporter.clone()))
        .build();

    let service = Service::new(
        Router::new()
            .hoop(Tracing::new(provider.tracer("test")))
            .get(inspect_context),
    );

    let mut response = TestClient::get("http://127.0.0.1:8698/")
        .add_header(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0bc902b7-01",
            true,
        )
        .add_header("baggage", "tenant=acme,region=ap-east", true)
        .send(&service)
        .await;

    let body = response.take_string().await.unwrap();
    assert_eq!(body, "span=true;baggage=tenant=acme,region=ap-east");

    provider.force_flush().expect("flush");
    let spans = exporter.get_finished_spans().expect("exported spans");
    assert_eq!(spans.len(), 1);
    assert_eq!(
        spans[0].span_context.trace_id().to_string(),
        "4bf92f3577b34da6a3ce929d0e0e4736"
    );

    // Public-endpoint mode starts a fresh root trace and links the untrusted remote span.
    let public_exporter = InMemorySpanExporter::default();
    let public_provider = SdkTracerProvider::builder()
        .with_span_processor(SimpleSpanProcessor::new(public_exporter.clone()))
        .build();
    let public_service = Service::new(
        Router::new()
            .hoop(Tracing::new(public_provider.tracer("test")).public_endpoint(true))
            .get(inspect_context),
    );
    let mut public_res = TestClient::get("http://127.0.0.1:8698/")
        .add_header(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0bc902b7-01",
            true,
        )
        .add_header("baggage", "tenant=public", true)
        .send(&public_service)
        .await;
    assert_eq!(
        public_res.take_string().await.unwrap(),
        "span=true;baggage=tenant=public"
    );
    public_provider.force_flush().expect("flush");
    let public_spans = public_exporter
        .get_finished_spans()
        .expect("exported public spans");
    assert_eq!(public_spans.len(), 1);
    assert_ne!(
        public_spans[0].span_context.trace_id().to_string(),
        "4bf92f3577b34da6a3ce929d0e0e4736"
    );
    assert_eq!(
        public_spans[0].parent_span_id,
        opentelemetry::SpanId::INVALID
    );
    assert_eq!(public_spans[0].links.len(), 1);
    assert_eq!(
        public_spans[0].links[0].span_context.trace_id().to_string(),
        "4bf92f3577b34da6a3ce929d0e0e4736"
    );
}
