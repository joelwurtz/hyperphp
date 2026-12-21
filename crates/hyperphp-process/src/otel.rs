//! The export of the OpenTelemetry traces, logs and metrics (`otel` feature): OTLP over HTTP, as
//! the standard `OTEL_*` variables configure it (`OTEL_EXPORTER_OTLP_ENDPOINT`,
//! `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_EXPORTER_OTLP_PROTOCOL`, `OTEL_SERVICE_NAME`,
//! `OTEL_TRACES_SAMPLER`, `OTEL_METRIC_EXPORT_INTERVAL`...).
//!
//! Each process exports its own traces and logs: a worker process installs its exporters after the
//! fork. The metrics are the server's, in its process only.

use std::{fmt, str::FromStr, sync::OnceLock};

use opentelemetry::{
    Context, KeyValue, global,
    trace::{Link, SpanKind, TraceContextExt, TraceId},
};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{ExporterBuildError, LogExporter, MetricExporter, SpanExporter};
use opentelemetry_sdk::{
    Resource,
    logs::{SdkLogger, SdkLoggerProvider},
    metrics::SdkMeterProvider,
    propagation::TraceContextPropagator,
    trace::{Config, Sampler, SamplingResult, SdkTracerProvider, ShouldSample},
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
/// A trace that starts here, without a parent, is sampled at the ratio of the first of `rules`
/// that matches its span, or else as `OTEL_TRACES_SAMPLER` says. A span with a parent is always
/// sampled as `OTEL_TRACES_SAMPLER` says: by default, as its parent.
///
/// The service is `hyperphp` unless `OTEL_SERVICE_NAME` or `OTEL_RESOURCE_ATTRIBUTES` name it.
pub fn install(rules: Vec<SampleRule>) -> Result<SdkTracerProvider, ExporterBuildError> {
    let exporter = SpanExporter::builder().with_http().build()?;
    let mut provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource());
    if !rules.is_empty() {
        provider = provider.with_sampler(RuleSampler {
            rules,
            fallback: Config::default().sampler,
        });
    }
    let provider = provider.build();
    global::set_tracer_provider(provider.clone());
    global::set_text_map_propagator(TraceContextPropagator::new());

    Ok(provider)
}

/// The sampling ratio of the traces of the requests to a host and a path, from
/// `[HOST]/PATH=RATIO`: `HOST` is a name, or `*.domain` for its subdomains, any host without it;
/// `PATH` is a path, or a prefix ending with `*`. `RATIO` goes from 0 (none) to 1 (all).
///
/// It reads the attributes `server.address` and `url.path` that the span has from its start.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleRule {
    host: Option<String>,
    path: String,
    prefix: bool,
    ratio: f64,
}

impl SampleRule {
    fn matches(&self, host: Option<&str>, path: &str) -> bool {
        let host_matches = match (&self.host, host) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(rule), Some(host)) => match rule.strip_prefix("*.") {
                Some(domain) => host
                    .len()
                    .checked_sub(domain.len() + 1)
                    .is_some_and(|dot| host.as_bytes()[dot] == b'.' && host[dot + 1..].eq_ignore_ascii_case(domain)),
                None => host.eq_ignore_ascii_case(rule),
            },
        };
        host_matches
            && if self.prefix {
                path.starts_with(&self.path)
            } else {
                path == self.path
            }
    }
}

/// A [`SampleRule`] that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSampleRule(String);

impl fmt::Display for InvalidSampleRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid sampling rule `{}`: expected `[HOST]/PATH=RATIO`, RATIO from 0 to 1",
            self.0
        )
    }
}

impl std::error::Error for InvalidSampleRule {}

impl FromStr for SampleRule {
    type Err = InvalidSampleRule;

    fn from_str(rule: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidSampleRule(rule.to_owned());
        let (target, ratio) = rule.rsplit_once('=').ok_or_else(invalid)?;
        let ratio: f64 = ratio.trim().parse().map_err(|_| invalid())?;
        if !(0.0..=1.0).contains(&ratio) {
            return Err(invalid());
        }
        let slash = target.find('/').ok_or_else(invalid)?;
        let (host, path) = target.split_at(slash);
        let (path, prefix) = match path.strip_suffix('*') {
            Some(path) => (path, true),
            None => (path, false),
        };
        Ok(Self {
            host: (!host.is_empty()).then(|| host.to_owned()),
            path: path.to_owned(),
            prefix,
            ratio,
        })
    }
}

/// The sampler of [`install`] with rules.
#[derive(Debug, Clone)]
struct RuleSampler {
    rules: Vec<SampleRule>,
    fallback: Box<dyn ShouldSample>,
}

impl ShouldSample for RuleSampler {
    fn should_sample(
        &self,
        parent_context: Option<&Context>,
        trace_id: TraceId,
        name: &str,
        span_kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[Link],
    ) -> SamplingResult {
        let has_parent = parent_context.is_some_and(|context| context.span().span_context().is_valid());
        let rule = if has_parent {
            None
        } else {
            let attribute = |key: &str| {
                attributes
                    .iter()
                    .find(|attribute| attribute.key.as_str() == key)
                    .map(|attribute| attribute.value.as_str())
            };
            let host = attribute("server.address");
            let path = attribute("url.path");
            path.and_then(|path| self.rules.iter().find(|rule| rule.matches(host.as_deref(), &path)))
        };
        match rule {
            Some(rule) => Sampler::TraceIdRatioBased(rule.ratio).should_sample(
                parent_context,
                trace_id,
                name,
                span_kind,
                attributes,
                links,
            ),
            None => self
                .fallback
                .should_sample(parent_context, trace_id, name, span_kind, attributes, links),
        }
    }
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

/// Makes the OTLP exporter the meter provider of this process (`opentelemetry::global`): it sends
/// the metrics every `OTEL_METRIC_EXPORT_INTERVAL` (60 s by default), cumulative unless
/// `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE` says `delta`. Call
/// [`SdkMeterProvider::shutdown`] on the result before the process exits: it sends the last ones.
pub fn install_metrics() -> Result<SdkMeterProvider, ExporterBuildError> {
    let exporter = MetricExporter::builder().with_http().build()?;
    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter)
        .with_resource(resource())
        .build();
    global::set_meter_provider(provider.clone());

    Ok(provider)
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

#[cfg(test)]
mod tests {
    use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceState};
    use opentelemetry_sdk::trace::SamplingDecision;

    use super::*;

    fn sampled(sampler: &RuleSampler, parent: Option<&Context>, host: &str, path: &str) -> bool {
        let attributes = [
            KeyValue::new("server.address", host.to_owned()),
            KeyValue::new("url.path", path.to_owned()),
        ];
        let result = sampler.should_sample(
            parent,
            TraceId::from(0x7fff_ffff_ffff_ffff_ffff_ffff_ffff_ffff_u128),
            "GET",
            &SpanKind::Server,
            &attributes,
            &[],
        );
        result.decision == SamplingDecision::RecordAndSample
    }

    #[test]
    fn the_first_rule_that_matches_the_host_and_the_path_samples_a_trace() {
        let sampler = RuleSampler {
            rules: vec![
                "api.example.com/agent-*=0".parse().unwrap(),
                "*.example.com/admin=0".parse().unwrap(),
                "/health=0".parse().unwrap(),
            ],
            fallback: Box::new(Sampler::AlwaysOn),
        };

        assert!(!sampled(&sampler, None, "api.example.com", "/agent-project"));
        assert!(!sampled(&sampler, None, "API.example.com", "/agent-"));
        assert!(sampled(&sampler, None, "www.example.com", "/agent-project"));
        assert!(!sampled(&sampler, None, "www.example.com", "/admin"));
        assert!(sampled(&sampler, None, "www.example.com", "/admin/users"));
        assert!(sampled(&sampler, None, "example.com", "/admin"));
        assert!(sampled(&sampler, None, "notexample.com", "/admin"));
        assert!(!sampled(&sampler, None, "anything", "/health"));
        assert!(sampled(&sampler, None, "anything", "/"));
    }

    #[test]
    fn a_span_with_a_parent_is_sampled_as_the_fallback_says() {
        let sampler = RuleSampler {
            rules: vec!["/agent-*=0".parse().unwrap()],
            fallback: Box::new(Sampler::ParentBased(Box::new(Sampler::AlwaysOff))),
        };
        let parent = Context::new().with_remote_span_context(SpanContext::new(
            TraceId::from(1_u128),
            SpanId::from(1_u64),
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        ));

        assert!(sampled(&sampler, Some(&parent), "example.com", "/agent-project"));
        assert!(!sampled(&sampler, None, "example.com", "/other"));
    }

    #[test]
    fn rules_parse() {
        assert_eq!(
            "/agent-*=0.0001".parse::<SampleRule>().unwrap(),
            SampleRule {
                host: None,
                path: "/agent-".to_owned(),
                prefix: true,
                ratio: 0.0001,
            }
        );
        for invalid in ["/x", "example.com=1", "/x=2", "/x=-1", "/x=a"] {
            assert!(invalid.parse::<SampleRule>().is_err(), "{invalid}");
        }
    }
}
