//! Prometheus metrics of the PHP requests and of the pool (`metrics` feature), with
//! `prometheus-client`.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use http::StatusCode;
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

use crate::{Pool, PoolStats};

/// Seconds, from 1 ms to 30 s.
const BUCKETS: [f64; 14] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PoolLabel {
    pool: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct RequestLabels {
    pool: String,
    status: u16,
}

/// The metrics of the requests a [`PhpLayer`](crate::PhpLayer) gives to PHP, and of its pool.
///
/// Registered with the `hyperphp` prefix, with the name of the pool in the label `pool`:
///
/// - `hyperphp_php_requests_total{pool, status}`: the PHP requests answered, by status;
/// - `hyperphp_php_request_duration_seconds{pool}`: from the request to the end of its response;
/// - `hyperphp_php_queue_time_seconds{pool}`: the wait for a worker;
/// - `hyperphp_php_requests_in_flight{pool}`: the requests not answered yet;
/// - `hyperphp_workers`, `hyperphp_workers_ready`, `hyperphp_workers_busy`,
///   `hyperphp_queue_length`: the pool, when the metrics are read.
#[derive(Debug)]
pub struct PhpMetrics {
    pool: String,
    requests: Family<RequestLabels, Counter>,
    duration: Histogram,
    queue_time: Histogram,
    in_flight: Gauge,
}

impl PhpMetrics {
    pub fn new(registry: &mut Registry, pool: &Pool) -> Arc<Self> {
        Self::for_pools(registry, std::slice::from_ref(pool)).remove(0)
    }

    /// The metrics of several pools in one registry, in their order.
    pub fn for_pools(registry: &mut Registry, pools: &[Pool]) -> Vec<Arc<Self>> {
        type Histograms = Family<PoolLabel, Histogram, fn() -> Histogram>;

        let requests = Family::<RequestLabels, Counter>::default();
        let duration: Histograms = Family::new_with_constructor(|| Histogram::new(BUCKETS));
        let queue_time: Histograms = Family::new_with_constructor(|| Histogram::new(BUCKETS));
        let in_flight = Family::<PoolLabel, Gauge>::default();

        let registry = registry.sub_registry_with_prefix("hyperphp");
        registry.register("php_requests", "PHP requests answered, by status", requests.clone());
        registry.register_with_unit(
            "php_request_duration",
            "Time from a PHP request to the end of its response",
            Unit::Seconds,
            duration.clone(),
        );
        registry.register_with_unit(
            "php_queue_time",
            "Time a PHP request waited for a worker",
            Unit::Seconds,
            queue_time.clone(),
        );
        registry.register(
            "php_requests_in_flight",
            "PHP requests not answered yet",
            in_flight.clone(),
        );
        registry.register_collector(Box::new(PoolCollector(pools.to_vec())));

        pools
            .iter()
            .map(|pool| {
                let label = PoolLabel {
                    pool: pool.name().to_owned(),
                };
                Arc::new(Self {
                    requests: requests.clone(),
                    duration: duration.get_or_create(&label).clone(),
                    queue_time: queue_time.get_or_create(&label).clone(),
                    in_flight: in_flight.get_or_create(&label).clone(),
                    pool: label.pool,
                })
            })
            .collect()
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
                .get_or_create(&RequestLabels {
                    pool: self.metrics.pool.clone(),
                    status: status.as_u16(),
                })
                .inc();
            self.metrics.duration.observe(self.start.elapsed().as_secs_f64());
        }
    }
}

/// The state of the pools, read with the metrics.
#[derive(Debug)]
struct PoolCollector(Vec<Pool>);

impl Collector for PoolCollector {
    fn encode(&self, mut encoder: DescriptorEncoder) -> Result<(), std::fmt::Error> {
        let stats = self
            .0
            .iter()
            .map(|pool| (pool.name(), pool.stats()))
            .collect::<Vec<_>>();
        type Read = fn(&PoolStats) -> usize;
        let gauges: [(&str, &str, Read); 4] = [
            ("workers", "PHP workers.", |stats| stats.workers),
            (
                "workers_ready",
                "PHP workers started, their worker script booted.",
                |stats| stats.ready,
            ),
            ("workers_busy", "PHP workers running a request.", |stats| stats.busy),
            ("queue_length", "PHP requests waiting for a worker.", |stats| {
                stats.queued
            }),
        ];
        for (name, help, read) in gauges {
            let mut metric = encoder.encode_descriptor(name, help, None, MetricType::Gauge)?;
            for (pool, stats) in &stats {
                let label = PoolLabel {
                    pool: (*pool).to_owned(),
                };
                let value = i64::try_from(read(stats)).unwrap_or(i64::MAX);
                ConstGauge::new(value).encode(metric.encode_family(&label)?)?;
            }
        }
        Ok(())
    }
}
