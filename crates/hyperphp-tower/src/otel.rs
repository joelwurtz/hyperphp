//! OpenTelemetry traces of the PHP requests (`otel` feature).
//!
//! A [`PhpLayer`](crate::PhpLayer) on a pool built with [`PoolBuilder::trace`](crate::PoolBuilder::trace)
//! records a server span for each PHP request, a child of the trace of the client when it sends
//! one (`traceparent`), from the request to the end of its response. When the span is sampled, the
//! worker records its own under it: the wait for a worker, the request in PHP, and the functions
//! of [`TraceConfig`].
//!
//! [`install`] exports the spans with OTLP over HTTP: call it before the pool starts, so that the
//! worker processes export theirs as well.

use http::{HeaderMap, StatusCode, Version, header, request::Parts};
use hyperphp_sapi::request::TraceParent;
use opentelemetry::{
    KeyValue,
    global::{self, BoxedSpan, BoxedTracer},
    propagation::Extractor,
    trace::{Span, SpanKind, Status, Tracer},
};

pub use hyperphp_process::otel::{install, install_logs, log_layer};
pub use hyperphp_sapi::TraceConfig;

use crate::PhpScript;

/// The tracer of the server spans.
pub(crate) fn tracer() -> BoxedTracer {
    global::tracer("hyperphp")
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
    method: String,
}

impl RequestSpan {
    /// Starts the span of a request, and gives what the worker needs when it is sampled.
    pub(crate) fn start(tracer: &BoxedTracer, parts: &Parts, script: &PhpScript) -> (Self, Option<TraceParent>) {
        let parent = global::get_text_map_propagator(|propagator| propagator.extract(&Headers(&parts.headers)));
        let method = parts.method.as_str().to_owned();

        let mut span = tracer
            .span_builder(method.clone())
            .with_kind(SpanKind::Server)
            .start_with_context(tracer, &parent);
        // The attributes only for a span recorded: the sampler decided without them.
        if !span.is_recording() {
            return (Self { span, method }, None);
        }

        // Without a route, the script: few names, as a route would give.
        span.update_name(format!("{method} {}", script.name));
        span.set_attribute(KeyValue::new("http.request.method", method.clone()));
        span.set_attribute(KeyValue::new("url.path", parts.uri.path().to_owned()));
        span.set_attribute(KeyValue::new("url.scheme", if script.https { "https" } else { "http" }));
        span.set_attribute(KeyValue::new(
            "network.protocol.version",
            protocol_version(parts.version),
        ));
        if let Some(query) = parts.uri.query() {
            span.set_attribute(KeyValue::new("url.query", query.to_owned()));
        }
        let authority = parts
            .headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok()?.parse::<http::uri::Authority>().ok())
            .or_else(|| parts.uri.authority().cloned());
        if let Some(authority) = authority {
            span.set_attribute(KeyValue::new("server.address", authority.host().to_owned()));
            if let Some(port) = authority.port_u16() {
                span.set_attribute(KeyValue::new("server.port", i64::from(port)));
            }
        }
        if let Some(agent) = parts.headers.get(header::USER_AGENT).and_then(|h| h.to_str().ok()) {
            span.set_attribute(KeyValue::new("user_agent.original", agent.to_owned()));
        }
        if let Some(peer) = script.remote_addr {
            span.set_attribute(KeyValue::new("client.address", peer.ip().to_string()));
        }

        let context = span.span_context();
        let trace = context.is_sampled().then(|| TraceParent {
            trace_id: context.trace_id().to_bytes(),
            span_id: context.span_id().to_bytes(),
        });
        (Self { span, method }, trace)
    }

    /// The response started with `status`, from the application `route` when it named one.
    pub(crate) fn respond(&mut self, status: StatusCode, route: Option<&str>) {
        if !self.span.is_recording() {
            return;
        }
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
        self.span.end();
    }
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
