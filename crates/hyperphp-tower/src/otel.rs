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

use std::{sync::Arc, time::SystemTime};

use http::{HeaderMap, StatusCode, Version, header, request::Parts};
use hyperphp_sapi::request::TraceParent;
use opentelemetry::{
    Context, KeyValue,
    global::{self, BoxedSpan, BoxedTracer},
    propagation::Extractor,
    trace::{Span, SpanKind, Status, TraceContextExt, Tracer},
};
use tracing_opentelemetry::OpenTelemetrySpanExt;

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
    tracer: Arc<BoxedTracer>,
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
    pub(crate) fn start(tracer: &Arc<BoxedTracer>, parts: &Parts, script: &PhpScript) -> (Self, Option<TraceParent>) {
        let parent = parent(&parts.headers);
        let method = parts.method.as_str().to_owned();

        let mut span = tracer
            .span_builder(method.clone())
            .with_kind(SpanKind::Server)
            .start_with_context(&**tracer, &parent);
        // The attributes only for a span recorded: the sampler decided without them.
        let trace = if span.is_recording() {
            set_request_attributes(&mut span, &method, parts, script);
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
            tracer: tracer.clone(),
            method,
            send: None,
            sent: 0,
        };
        (this, trace)
    }

    /// The request body was read from `start` to now, before the request went to a worker. A
    /// body larger than the buffer goes on to PHP as it reads it.
    pub(crate) fn body_read(&self, start: SystemTime) {
        if self.span.is_recording() {
            self.tracer
                .span_builder("read body")
                .with_start_time(start)
                .start_with_context(&*self.tracer, &self.context)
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
        self.send = Some(
            self.tracer
                .span_builder("send response")
                .start_with_context(&*self.tracer, &self.context),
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

/// The attributes of the server span of a request, until its response.
fn set_request_attributes(span: &mut BoxedSpan, method: &str, parts: &Parts, script: &PhpScript) {
    // Without a route, the script: few names, as a route would give.
    span.update_name(format!("{method} {}", script.name));
    span.set_attribute(KeyValue::new("http.request.method", method.to_owned()));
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
