//! Logs, traces and metrics for an OpenTelemetry Collector.
//!
//! Off unless `OTEL_EXPORTER_OTLP_ENDPOINT` is set; logs then only go to
//! stderr. The SDK reads that and the other standard `OTEL_*` variables.
//!
//! A job's URL is all it takes to read the job, so a trace holds the route
//! (`/jobs/{id}`), never the id.

use std::io::IsTerminal;
use std::sync::LazyLock;
use std::time::{Instant, SystemTime};

use axum::extract::{FromRequestParts, MatchedPath, Request};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::metrics::Histogram;
use opentelemetry::trace::{Span, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue, global};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::client::Client;

const SCOPE: &str = "sheetsolver";

/// How long requests take, with the buckets of the semantic conventions.
static DURATION: LazyLock<Histogram<f64>> = LazyLock::new(|| {
    global::meter(SCOPE)
        .f64_histogram("http.server.request.duration")
        .with_unit("s")
        .with_boundaries(vec![
            0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
        ])
        .build()
});

/// Sends what is still waiting when it is dropped.
#[derive(Debug, Default)]
pub struct Guard {
    logs: Option<SdkLoggerProvider>,
    traces: Option<SdkTracerProvider>,
    metrics: Option<SdkMeterProvider>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        // A Collector that is gone is no reason to fail.
        let _ = self.traces.take().map(|provider| provider.shutdown());
        let _ = self.metrics.take().map(|provider| provider.shutdown());
        let _ = self.logs.take().map(|provider| provider.shutdown());
    }
}

/// Starts logging, and sending if a Collector is set. Call it once, outside
/// a Tokio runtime, and keep the guard until the end.
pub fn start() -> anyhow::Result<Guard> {
    // The exporter's own HTTP client logs too; sending that would never end.
    let filter = || EnvFilter::new("warn,api=info,hyper=off,reqwest=off,opentelemetry=off");
    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_filter(EnvFilter::new("warn,api=info"));
    let registry = tracing_subscriber::registry().with(stderr);
    if std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_none_or(|value| value.is_empty()) {
        registry.init();
        return Ok(Guard::default());
    }

    let mut resource = Resource::builder();
    if std::env::var_os("OTEL_SERVICE_NAME").is_none() {
        resource = resource.with_service_name(SCOPE);
    }
    let resource = resource.build();
    let logs = SdkLoggerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(
            opentelemetry_otlp::LogExporter::builder()
                .with_http()
                .build()?,
        )
        .build();
    let traces = SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(
            opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .build()?,
        )
        .build();
    let metrics = SdkMeterProvider::builder()
        .with_resource(resource)
        .with_periodic_exporter(
            opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .build()?,
        )
        .build();
    registry
        .with(OpenTelemetryTracingBridge::new(&logs).with_filter(filter()))
        .init();
    global::set_tracer_provider(traces.clone());
    global::set_meter_provider(metrics.clone());
    Ok(Guard {
        logs: Some(logs),
        traces: Some(traces),
        metrics: Some(metrics),
    })
}

/// Traces and measures API requests, and failed requests for files. An event
/// stream lasts as long as its job, so it is left out.
pub async fn requests(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned());
    if route.as_deref() == Some("/jobs/{id}/events") {
        return next.run(request).await;
    }
    let (started, clock) = (SystemTime::now(), Instant::now());
    let method = match *request.method() {
        Method::GET | Method::HEAD | Method::POST | Method::DELETE | Method::OPTIONS => {
            request.method().to_string()
        }
        _ => "_OTHER".to_owned(),
    };
    let path = route
        .clone()
        .unwrap_or_else(|| request.uri().path().to_owned());
    let agent = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let (mut parts, body) = request.into_parts();
    let Ok(Client(client)) = Client::from_request_parts(&mut parts, &()).await;
    let request = Request::from_parts(parts, body);

    let name = route
        .as_ref()
        .map_or_else(|| method.clone(), |route| format!("{method} {route}"));
    // A new trace: visitors don't get to choose its id.
    let begin = || {
        let tracer = global::tracer(SCOPE);
        let span = tracer
            .span_builder(name.clone())
            .with_kind(SpanKind::Server)
            .with_start_time(started)
            .start_with_context(&tracer, &Context::new());
        Context::new().with_span(span)
    };
    let (context, response) = if route.is_some() {
        let context = begin();
        let response = in_context(context.clone(), next.run(request)).await;
        (context, response)
    } else {
        // A file of the web UI, or nothing we have.
        let response = next.run(request).await;
        if !response.status().is_client_error() && !response.status().is_server_error() {
            return response;
        }
        (begin(), response)
    };

    let status = response.status();
    let mut labels = vec![
        KeyValue::new("http.request.method", method),
        KeyValue::new("http.response.status_code", i64::from(status.as_u16())),
    ];
    if let Some(route) = route {
        labels.push(KeyValue::new("http.route", route));
    }
    DURATION.record(clock.elapsed().as_secs_f64(), &labels);
    let span = context.span();
    span.set_attributes(labels);
    span.set_attribute(KeyValue::new("url.path", path));
    span.set_attribute(KeyValue::new("user_agent.original", agent));
    if let Some(client) = client {
        span.set_attribute(KeyValue::new("client.address", client.to_string()));
    }
    if status >= StatusCode::INTERNAL_SERVER_ERROR {
        span.set_status(Status::error(""));
    }
    span.end();
    response
}

/// Runs a future with this trace context, so that its log entries and spans
/// belong to the trace.
async fn in_context<F: Future>(context: Context, future: F) -> F::Output {
    use opentelemetry::trace::FutureExt;
    future.with_context(context).await
}

/// The search of one job, as a step of the request that submitted it.
#[derive(Debug)]
pub struct Search(global::BoxedSpan);

impl Search {
    /// Starts the step.
    pub fn start(parent: &Context) -> Self {
        let tracer = global::tracer(SCOPE);
        Search(tracer.start_with_context("solve", parent))
    }

    /// Ends it with how the job ended, or why it failed.
    pub fn end(mut self, outcome: Result<&'static str, &str>, plans: u32) {
        self.0
            .set_attribute(KeyValue::new("job.plans_found", i64::from(plans)));
        match outcome {
            Ok(ended_by) => self
                .0
                .set_attribute(KeyValue::new("job.ended_by", ended_by)),
            Err(message) => self.0.set_status(Status::error(message.to_owned())),
        }
        self.0.end();
    }
}
