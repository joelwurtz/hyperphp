//! The export of the OpenTelemetry traces and logs (`otel` feature): OTLP over HTTP, as the
//! standard `OTEL_*` variables configure it (`OTEL_EXPORTER_OTLP_ENDPOINT`,
//! `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_EXPORTER_OTLP_PROTOCOL`, `OTEL_SERVICE_NAME`,
//! `OTEL_TRACES_SAMPLER`...).
//!
//! Each process exports its own: a worker process installs its exporters after the fork.

use std::sync::OnceLock;

use opentelemetry::{KeyValue, global};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{ExporterBuildError, LogExporter, SpanExporter};
use opentelemetry_sdk::{
    Resource,
    logs::{SdkLogger, SdkLoggerProvider},
    propagation::TraceContextPropagator,
    trace::SdkTracerProvider,
};
use tracing::{Level, Subscriber};
use tracing_subscriber::{
    Layer,
    filter::{LevelFilter, Targets},
    registry::LookupSpan,
};

/// Makes the OTLP exporter the tracer provider of this process (`opentelemetry::global`), with
/// the W3C trace context propagator. Call [`SdkTracerProvider::shutdown`] on the result before the
/// process exits: it sends the spans not sent yet.
///
/// The service is `hyperphp` unless `OTEL_SERVICE_NAME` or `OTEL_RESOURCE_ATTRIBUTES` name it.
pub fn install() -> Result<SdkTracerProvider, ExporterBuildError> {
    let exporter = SpanExporter::builder().with_http().build()?;
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource())
        .build();
    global::set_tracer_provider(provider.clone());
    global::set_text_map_propagator(TraceContextPropagator::new());

    Ok(provider)
}

static LOGS: OnceLock<OpenTelemetryTracingBridge<SdkLoggerProvider, SdkLogger>> = OnceLock::new();

/// Exports the events of [`log_layer`] with OTLP, from now on. Call
/// [`SdkLoggerProvider::shutdown`] on the result before the process exits: it sends the records not
/// sent yet.
pub fn install_logs() -> Result<SdkLoggerProvider, ExporterBuildError> {
    let exporter = LogExporter::builder().with_http().build()?;
    let provider = SdkLoggerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource())
        .build();
    let _ = LOGS.set(OpenTelemetryTracingBridge::new(&provider));

    Ok(provider)
}

/// The layer of the subscriber that exports the logs, once [`install_logs`] ran in the process: a
/// worker process installs it after the fork, with the subscriber it inherited.
///
/// It takes what PHP logs (the targets `php` and `php::stderr`), at every level, and the other
/// events from info up, without the ones of the export itself.
pub fn log_layer<S: Subscriber + for<'a> LookupSpan<'a>>() -> impl Layer<S> {
    let filter = Targets::new()
        .with_default(Level::INFO)
        .with_target("php", Level::TRACE)
        .with_target("opentelemetry", LevelFilter::OFF)
        .with_target("reqwest", LevelFilter::OFF)
        .with_target("hyper", LevelFilter::OFF)
        .with_target("h2", LevelFilter::OFF);
    LogLayer.with_filter(filter)
}

struct LogLayer;

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for LogLayer {
    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if let Some(logs) = LOGS.get() {
            logs.on_event(event, ctx);
        }
    }
}

/// The process, and the service unless the variables name it.
fn resource() -> Resource {
    let resource = Resource::builder().with_attribute(KeyValue::new("process.pid", i64::from(std::process::id())));
    let named = std::env::var_os("OTEL_SERVICE_NAME").is_some()
        || std::env::var("OTEL_RESOURCE_ATTRIBUTES").is_ok_and(|attributes| attributes.contains("service.name="));
    if named {
        resource
    } else {
        resource.with_service_name("hyperphp")
    }
    .build()
}
