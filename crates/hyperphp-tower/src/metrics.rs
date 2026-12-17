//! Prometheus metrics of the PHP requests and of the pool (`metrics` feature), with
//! `prometheus-client`.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use http::StatusCode;
use http_body::{Body, Frame, SizeHint};
use prometheus_client::{
    collector::Collector,
    encoding::{DescriptorEncoder, EncodeLabelSet, EncodeMetric},
    metrics::{
        MetricType,
        counter::Counter,
        family::Family,
        gauge::{ConstGauge, Gauge},
        histogram::Histogram,
    },
    registry::{Registry, Unit},
};

use crate::Pool;

/// Seconds, from 1 ms to 30 s.
const BUCKETS: [f64; 14] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct StatusLabel {
    status: u16,
}

/// The metrics of the requests a [`PhpLayer`](crate::PhpLayer) gives to PHP, and of its pool.
///
/// Registered with the `hyperphp` prefix:
///
/// - `hyperphp_php_requests_total{status}`: the PHP requests answered, by status;
/// - `hyperphp_php_request_duration_seconds`: from the request to the end of its response;
/// - `hyperphp_php_queue_time_seconds`: the wait for a worker;
/// - `hyperphp_php_requests_in_flight`: the requests not answered yet;
/// - `hyperphp_workers`, `hyperphp_workers_busy`, `hyperphp_queue_length`: the pool, when the
///   metrics are read.
#[derive(Debug)]
pub struct PhpMetrics {
    requests: Family<StatusLabel, Counter>,
    duration: Histogram,
    queue_time: Histogram,
    in_flight: Gauge,
}

impl PhpMetrics {
    pub fn new(registry: &mut Registry, pool: &Pool) -> Arc<Self> {
        let metrics = Arc::new(Self {
            requests: Family::default(),
            duration: Histogram::new(BUCKETS),
            queue_time: Histogram::new(BUCKETS),
            in_flight: Gauge::default(),
        });

        let registry = registry.sub_registry_with_prefix("hyperphp");
        registry.register(
            "php_requests",
            "PHP requests answered, by status",
            metrics.requests.clone(),
        );
        registry.register_with_unit(
            "php_request_duration",
            "Time from a PHP request to the end of its response",
            Unit::Seconds,
            metrics.duration.clone(),
        );
        registry.register_with_unit(
            "php_queue_time",
            "Time a PHP request waited for a worker",
            Unit::Seconds,
            metrics.queue_time.clone(),
        );
        registry.register(
            "php_requests_in_flight",
            "PHP requests not answered yet",
            metrics.in_flight.clone(),
        );
        registry.register_collector(Box::new(PoolCollector(pool.clone())));

        metrics
    }
}

/// Counts a request from its start until its response ends, or the request is dropped.
pub(crate) struct RequestMetrics {
    metrics: Arc<PhpMetrics>,
    start: Instant,
    status: Option<StatusCode>,
}

impl RequestMetrics {
    pub(crate) fn start(metrics: Arc<PhpMetrics>) -> Self {
        metrics.in_flight.inc();
        Self {
            metrics,
            start: Instant::now(),
            status: None,
        }
    }

    /// The response started: it counts with `status` once it ends.
    pub(crate) fn respond(&mut self, status: StatusCode, queue_time: Option<Duration>) {
        self.status = Some(status);
        if let Some(queue_time) = queue_time {
            self.metrics.queue_time.observe(queue_time.as_secs_f64());
        }
    }
}

impl Drop for RequestMetrics {
    fn drop(&mut self) {
        self.metrics.in_flight.dec();
        // A request dropped before its response, its client gone, has no status.
        if let Some(status) = self.status {
            self.metrics
                .requests
                .get_or_create(&StatusLabel {
                    status: status.as_u16(),
                })
                .inc();
            self.metrics.duration.observe(self.start.elapsed().as_secs_f64());
        }
    }
}

/// A response body that ends the [`RequestMetrics`] of its request when it is dropped: after its
/// end, or when the client went away.
pub(crate) struct MeteredBody<B> {
    pub(crate) body: B,
    pub(crate) _metrics: RequestMetrics,
}

impl<B: Body<Data = Bytes> + Unpin> Body for MeteredBody<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        Pin::new(&mut self.get_mut().body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The state of the pool, read with the metrics.
#[derive(Debug)]
struct PoolCollector(Pool);

impl Collector for PoolCollector {
    fn encode(&self, mut encoder: DescriptorEncoder) -> Result<(), std::fmt::Error> {
        let stats = self.0.stats();
        for (name, help, value) in [
            ("workers", "PHP workers.", stats.workers),
            ("workers_busy", "PHP workers running a request.", stats.busy),
            ("queue_length", "PHP requests waiting for a worker.", stats.queued),
        ] {
            let metric = encoder.encode_descriptor(name, help, None, MetricType::Gauge)?;
            ConstGauge::new(i64::try_from(value).unwrap_or(i64::MAX)).encode(metric)?;
        }
        Ok(())
    }
}
