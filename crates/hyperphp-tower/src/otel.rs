//! OpenTelemetry traces of the PHP requests (`otel` feature).
//!
//! A [`PhpLayer`](crate::PhpLayer) on a pool built with [`PoolBuilder::trace`](crate::PoolBuilder::trace)
//! records a server span for each PHP request, from the request to the end of its response, with
//! `read body` and `send response` under it. Its parent is the span the service is called in,
//! from [`tracing`] with `tracing-opentelemetry` or from the OpenTelemetry context, so that PHP
//! joins the trace of the program; otherwise the trace of the client when it sends one
//! (`traceparent`). When the span is sampled, the worker records its own under it: the wait for a
//! worker, the request in PHP, and the functions of [`TraceConfig`].
//!
//! [`install`] exports the spans with OTLP over HTTP: call it before the pool starts, so that the
//! worker processes export theirs as well.
//!
//! A layer on a pool built with [`PoolBuilder::export_metrics`](crate::PoolBuilder::export_metrics)
//! counts every request, sampled or not, with the meter provider of the process
//! ([`install_metrics`]), as the semantic conventions of HTTP name the metrics:
//!
//! - `http.server.request.duration`: from the request to the end of its response, by
//!   `http.request.method`, `url.scheme`, `network.protocol.version`, `http.response.status_code`,
//!   `http.route` when the application gave one, and `error.type` for a 5xx;
//! - `http.server.active_requests`: the requests not answered yet, by method and scheme;
//! - `hyperphp.queue.duration`: the wait for a worker;
//! - `hyperphp.workers`, `hyperphp.workers.ready`, `hyperphp.workers.busy`,
//!   `hyperphp.queue.length`: the pool, at each export.

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use http::{HeaderMap, Method, StatusCode, Version, header, request::Parts};
use hyperphp_sapi::request::TraceParent;
use opentelemetry::{
    Context, KeyValue,
    global::{self, BoxedSpan, BoxedTracer},
    metrics::{Histogram, ObservableGauge, UpDownCounter},
    propagation::Extractor,
    trace::{Span, SpanKind, Status, TraceContextExt, Tracer},
};
use tracing_opentelemetry::OpenTelemetrySpanExt;

pub use hyperphp_process::{
    otel::{InvalidSampleRule, SampleRule, install, install_logs, install_metrics, log_layer},
    profile,
};
pub use hyperphp_sapi::TraceConfig;

use crate::{PhpScript, Pool, PoolStats};

/// The query parameters whose values the traces never have, as the semantic conventions of
/// OpenTelemetry list them: [`PhpLayer::redact_query_parameter`](crate::PhpLayer::redact_query_parameter)
/// adds others.
pub const DEFAULT_REDACTED_QUERY_PARAMETERS: &[&str] = &["AWSAccessKeyId", "Signature", "sig", "X-Goog-Signature"];

/// The variable of `$_SERVER` with the span of the server for the request, as a W3C
/// `traceparent`: PHP links what it reports to the trace with it.
pub const TRACEPARENT_SERVER_VAR: &str = "HYPERPHP_TRACEPARENT";

/// What the server spans of a layer need.
pub(crate) struct Tracing {
    tracer: BoxedTracer,
    /// Query parameters whose values are `REDACTED` in `url.query`.
    redacted_query: Vec<String>,
}

impl Tracing {
    /// With the tracer provider of the process as it is now.
    pub(crate) fn new(redacted_query: Vec<String>) -> Self {
        Self {
            tracer: global::tracer("hyperphp"),
            redacted_query,
        }
    }

    pub(crate) fn redacted_query(&self) -> &[String] {
        &self.redacted_query
    }
}

struct Headers<'a>(&'a HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key)?.to_str().ok()
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(http::HeaderName::as_str).collect()
    }
}

/// The server span of a PHP request: it ends when it is dropped, with the response body.
pub(crate) struct RequestSpan {
    span: BoxedSpan,
    tracing: Arc<Tracing>,
    /// The context of `span`, for its children.
    context: Context,
    method: String,
    /// From the start of the response to its end.
    send: Option<BoxedSpan>,
    /// Bytes of the response body.
    sent: u64,
}

impl RequestSpan {
    /// Starts the span of a request, and gives what the worker needs when it is sampled.
    pub(crate) fn start(tracing: &Arc<Tracing>, parts: &Parts, script: &PhpScript) -> (Self, Option<TraceParent>) {
        let parent = parent(&parts.headers);
        let method = parts.method.as_str().to_owned();
        let authority = authority(parts);

        // The sampler decides with the host and the path, the other attributes are only for a span
        // recorded.
        let mut sampled = vec![KeyValue::new("url.path", parts.uri.path().to_owned())];
        if let Some(authority) = &authority {
            sampled.push(KeyValue::new("server.address", authority.host().to_owned()));
        }
        let tracer = &tracing.tracer;
        let mut span = tracer
            .span_builder(method.clone())
            .with_kind(SpanKind::Server)
            .with_attributes(sampled)
            .start_with_context(tracer, &parent);
        let trace = if span.is_recording() {
            set_request_attributes(&mut span, &method, parts, script, authority, &tracing.redacted_query);
            let context = span.span_context();
            context.is_sampled().then(|| TraceParent {
                trace_id: context.trace_id().to_bytes(),
                span_id: context.span_id().to_bytes(),
            })
        } else {
            None
        };

        let this = Self {
            context: Context::new().with_remote_span_context(span.span_context().clone()),
            span,
            tracing: tracing.clone(),
            method,
            send: None,
            sent: 0,
        };
        (this, trace)
    }

    /// The span as a W3C `traceparent`, recorded or not: the trace PHP reports in.
    pub(crate) fn traceparent(&self) -> String {
        let context = self.span.span_context();
        format!(
            "00-{}-{}-{:02x}",
            context.trace_id(),
            context.span_id(),
            context.trace_flags().to_u8()
        )
    }

    /// The request body was read from `start` to now, before the request went to a worker. A
    /// body larger than the buffer goes on to PHP as it reads it.
    pub(crate) fn body_read(&self, start: SystemTime) {
        if self.span.is_recording() {
            let tracer = &self.tracing.tracer;
            tracer
                .span_builder("read body")
                .with_start_time(start)
                .start_with_context(tracer, &self.context)
                .end();
        }
    }

    /// `len` more bytes of the response body.
    pub(crate) fn sent(&mut self, len: usize) {
        self.sent += len as u64;
    }

    /// The response started with `status`, from the application `route` when it named one.
    pub(crate) fn respond(&mut self, status: StatusCode, route: Option<&str>) {
        if !self.span.is_recording() {
            return;
        }
        let tracer = &self.tracing.tracer;
        self.send = Some(
            tracer
                .span_builder("send response")
                .start_with_context(tracer, &self.context),
        );
        self.span
            .set_attribute(KeyValue::new("http.response.status_code", i64::from(status.as_u16())));
        if let Some(route) = route {
            self.span.update_name(format!("{} {route}", self.method));
            self.span.set_attribute(KeyValue::new("http.route", route.to_owned()));
        }
        if status.is_server_error() {
            self.span
                .set_attribute(KeyValue::new("error.type", status.as_u16().to_string()));
            self.span.set_status(Status::error(""));
        }
    }
}

impl Drop for RequestSpan {
    fn drop(&mut self) {
        if let Some(send) = &mut self.send {
            send.end();
            self.span.set_attribute(KeyValue::new(
                "http.response.body.size",
                i64::try_from(self.sent).unwrap_or(i64::MAX),
            ));
        }
        self.span.end();
    }
}

/// Seconds, as the semantic conventions advise for `http.server.request.duration`.
const DURATION_BOUNDARIES: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// The instruments of the metrics of a layer, from the meter provider of the process.
pub(crate) struct Meters {
    duration: Histogram<f64>,
    queue: Histogram<f64>,
    active: UpDownCounter<i64>,
    /// `hyperphp.pool`, on the metrics of the pool.
    pool: [KeyValue; 1],
    /// Read at each export, as long as the meter provider lives.
    _gauges: [ObservableGauge<u64>; 4],
}

impl Meters {
    /// With the meter provider of the process as it is now.
    pub(crate) fn new(pool: &Pool) -> Self {
        let meter = global::meter("hyperphp");
        let attributes = [KeyValue::new("hyperphp.pool", pool.name().to_owned())];
        let gauge =
            |name: &'static str, unit: &'static str, description: &'static str, read: fn(&PoolStats) -> usize| {
                let (pool, attributes) = (pool.clone(), attributes.clone());
                meter
                    .u64_observable_gauge(name)
                    .with_unit(unit)
                    .with_description(description)
                    .with_callback(move |observer| observer.observe(read(&pool.stats()) as u64, &attributes))
                    .build()
            };
        Self {
            duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP server requests.")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
            queue: meter
                .f64_histogram("hyperphp.queue.duration")
                .with_unit("s")
                .with_description("Time a PHP request waited for a worker.")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
            active: meter
                .i64_up_down_counter("http.server.active_requests")
                .with_unit("{request}")
                .with_description("Number of active HTTP server requests.")
                .build(),
            pool: attributes.clone(),
            _gauges: [
                gauge("hyperphp.workers", "{worker}", "PHP workers.", |stats| stats.workers),
                gauge(
                    "hyperphp.workers.ready",
                    "{worker}",
                    "PHP workers started, their worker script booted.",
                    |stats| stats.ready,
                ),
                gauge(
                    "hyperphp.workers.busy",
                    "{worker}",
                    "PHP workers running a request.",
                    |stats| stats.busy,
                ),
                gauge(
                    "hyperphp.queue.length",
                    "{request}",
                    "PHP requests waiting for a worker.",
                    |stats| stats.queued,
                ),
            ],
        }
    }
}

/// Counts a request from its start until its response ends, or the request is dropped.
pub(crate) struct RequestMeter {
    meters: Arc<Meters>,
    start: Instant,
    /// The ones of `http.server.active_requests` first, then the ones of the response.
    attributes: Vec<KeyValue>,
    responded: bool,
}

/// Attributes of `http.server.active_requests`, at the start of [`RequestMeter::attributes`].
const ACTIVE_ATTRIBUTES: usize = 2;

impl RequestMeter {
    pub(crate) fn start(meters: Arc<Meters>, parts: &Parts, script: &PhpScript) -> Self {
        let mut attributes = Vec::with_capacity(ACTIVE_ATTRIBUTES + 4);
        attributes.push(KeyValue::new("http.request.method", known_method(&parts.method)));
        attributes.push(KeyValue::new("url.scheme", if script.https { "https" } else { "http" }));
        meters.active.add(1, &attributes);
        attributes.push(KeyValue::new(
            "network.protocol.version",
            protocol_version(parts.version),
        ));
        Self {
            meters,
            start: Instant::now(),
            attributes,
            responded: false,
        }
    }

    /// The response started with `status`, from the application `route` when it named one: it
    /// counts once it ends.
    pub(crate) fn respond(&mut self, status: StatusCode, route: Option<&str>, queue_time: Option<Duration>) {
        self.responded = true;
        if let Some(queue_time) = queue_time {
            self.meters.queue.record(queue_time.as_secs_f64(), &self.meters.pool);
        }
        self.attributes
            .push(KeyValue::new("http.response.status_code", i64::from(status.as_u16())));
        if let Some(route) = route {
            self.attributes.push(KeyValue::new("http.route", route.to_owned()));
        }
        if status.is_server_error() {
            self.attributes
                .push(KeyValue::new("error.type", status.as_u16().to_string()));
        }
    }
}

impl Drop for RequestMeter {
    fn drop(&mut self) {
        self.meters.active.add(-1, &self.attributes[..ACTIVE_ATTRIBUTES]);
        // A request dropped before its response, its client gone, has no status.
        if self.responded {
            self.meters
                .duration
                .record(self.start.elapsed().as_secs_f64(), &self.attributes);
        }
    }
}

/// The method, or `_OTHER` for one HTTP does not define: a client chooses it.
fn known_method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => "_OTHER",
    }
}

/// The host the request is for: its `Host` header, or else the authority of its URI.
fn authority(parts: &Parts) -> Option<http::uri::Authority> {
    parts
        .headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok()?.parse::<http::uri::Authority>().ok())
        .or_else(|| parts.uri.authority().cloned())
}

/// The attributes of the server span of a request, until its response, besides the ones of its
/// start.
fn set_request_attributes(
    span: &mut BoxedSpan,
    method: &str,
    parts: &Parts,
    script: &PhpScript,
    authority: Option<http::uri::Authority>,
    redacted_query: &[String],
) {
    // Without a route, the script: few names, as a route would give.
    span.update_name(format!("{method} {}", script.name));
    span.set_attribute(KeyValue::new("http.request.method", method.to_owned()));
    span.set_attribute(KeyValue::new("url.scheme", if script.https { "https" } else { "http" }));
    span.set_attribute(KeyValue::new(
        "network.protocol.version",
        protocol_version(parts.version),
    ));
    if let Some(query) = parts.uri.query() {
        span.set_attribute(KeyValue::new("url.query", redact_query(query, redacted_query)));
    }
    if let Some(port) = authority.and_then(|authority| authority.port_u16()) {
        span.set_attribute(KeyValue::new("server.port", i64::from(port)));
    }
    if let Some(agent) = parts.headers.get(header::USER_AGENT).and_then(|h| h.to_str().ok()) {
        span.set_attribute(KeyValue::new("user_agent.original", agent.to_owned()));
    }
    if let Some(peer) = script.remote_addr {
        span.set_attribute(KeyValue::new("client.address", peer.ip().to_string()));
    }
}

/// `query` with the values of the parameters of `redacted` replaced with `REDACTED`. A name is
/// compared as it is sent, without its percent-decoding.
fn redact_query(query: &str, redacted: &[String]) -> String {
    let mut out = String::with_capacity(query.len());
    for (i, pair) in query.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        match pair.split_once('=') {
            Some((name, _)) if redacted.iter().any(|r| r == name) => {
                out.push_str(name);
                out.push_str("=REDACTED");
            }
            _ => out.push_str(pair),
        }
    }
    out
}

/// The parent of the span of a request: the span of the program the service is called in, or
/// else the one of the client.
fn parent(headers: &HeaderMap) -> Context {
    let current = tracing::Span::current().context();
    if current.span().span_context().is_valid() {
        return current;
    }
    let current = Context::current();
    if current.span().span_context().is_valid() {
        return current;
    }
    global::get_text_map_propagator(|propagator| propagator.extract(&Headers(headers)))
}

fn protocol_version(version: Version) -> &'static str {
    match version {
        Version::HTTP_09 => "0.9",
        Version::HTTP_10 => "1.0",
        Version::HTTP_2 => "2",
        Version::HTTP_3 => "3",
        _ => "1.1",
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::{TraceContextExt, TraceId, TracerProvider as _};
    use opentelemetry_sdk::{propagation::TraceContextPropagator, trace::SdkTracerProvider};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    const CLIENT_TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

    #[test]
    fn the_values_of_the_redacted_parameters_are_not_in_the_query() {
        let redacted = ["key".to_owned(), "sig".to_owned()];
        assert_eq!(
            redact_query("key=secret&page=2&sig=abc&key=other&keys=1&flag", &redacted),
            "key=REDACTED&page=2&sig=REDACTED&key=REDACTED&keys=1&flag"
        );
        assert_eq!(redact_query("page=2", &redacted), "page=2");
    }

    #[test]
    fn the_span_of_the_program_comes_before_the_one_of_the_client() {
        global::set_text_map_propagator(TraceContextPropagator::new());
        let mut headers = HeaderMap::new();
        let traceparent = format!("00-{CLIENT_TRACE}-b7ad6b7169203331-01");
        headers.insert("traceparent", traceparent.parse().unwrap());

        let provider = SdkTracerProvider::builder().build();
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        tracing::subscriber::with_default(subscriber, || {
            let client = parent(&headers).span().span_context().clone();
            assert_eq!(client.trace_id(), TraceId::from_hex(CLIENT_TRACE).unwrap());

            let handler = tracing::info_span!("handler");
            let _entered = handler.enter();
            let program = handler.context().span().span_context().clone();
            assert!(program.is_valid());
            let parent = parent(&headers).span().span_context().clone();
            assert_eq!(parent.trace_id(), program.trace_id());
            assert_eq!(parent.span_id(), program.span_id());
        });
    }
}
