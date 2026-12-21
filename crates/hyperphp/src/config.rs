use std::{path::PathBuf, time::Duration};

use clap::{Parser, ValueEnum};

use crate::listener::ListenAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// `threads` with a thread safe (ZTS) PHP, `process` otherwise.
    Auto,
    /// One process, PHP runs on a pool of threads. Needs a ZTS PHP.
    Threads,
    /// A master process forks the workers, each runs one PHP request at a time, like php-fpm.
    Process,
}

/// A PHP application server: serves HTTP and runs PHP in the same binary.
#[derive(Debug, Clone, Parser)]
#[command(name = "hyperphp", version)]
pub struct Config {
    /// Document root.
    #[arg(default_value = ".")]
    pub root: PathBuf,

    /// Address to listen on: `host:port` or `unix:/path/to/socket`. Repeatable.
    #[arg(short, long = "listen", default_value = "127.0.0.1:8080")]
    pub listen: Vec<ListenAddr>,

    #[arg(long, value_enum, default_value_t = Mode::Auto)]
    pub mode: Mode,

    /// PHP workers: threads in `threads` mode, processes otherwise. Defaults to twice the
    /// number of CPUs.
    #[arg(short, long)]
    pub workers: Option<usize>,

    /// Threads serving the HTTP connections. Defaults to the number of CPUs.
    #[arg(long)]
    pub io_threads: Option<usize>,

    /// Requests a PHP worker serves before it is replaced, `process` mode only (0:
    /// never).
    #[arg(long, default_value_t = 0)]
    pub max_requests: u64,

    /// Requests waiting for a PHP worker. Above, requests wait for a slot in the queue.
    #[arg(long, default_value_t = 1024)]
    pub queue_size: usize,

    /// Time a request waits for a slot in the queue before a 503.
    #[arg(long, value_parser = parse_duration, default_value = "30s")]
    pub queue_timeout: Duration,

    /// Request bodies up to this size are read before PHP starts, so that a slow client does not
    /// hold a PHP worker. Larger bodies are streamed to PHP.
    #[arg(long, default_value_t = 1024 * 1024)]
    pub body_buffer_size: usize,

    /// Script that serves the paths that match no file (front controller). Empty to answer 404.
    #[arg(long, default_value = "index.php")]
    pub fallback: String,

    /// Worker script: started once per PHP worker, it serves the requests in a loop with
    /// `hyperphp_handle_request()`. Every request that is not a static file goes to it.
    #[arg(long)]
    pub worker: Option<PathBuf>,

    /// Index file of a directory.
    #[arg(long, default_value = "index.php")]
    pub index: String,

    /// Path to a php.ini file, or to the directory of one. By default PHP looks for it as the
    /// other SAPIs do (`PHPRC`, then the configuration path PHP was built with), and loads the
    /// `.ini` files of its scan directory (`PHP_INI_SCAN_DIR`).
    #[arg(short = 'c', long = "php-ini", conflicts_with = "no_php_ini")]
    pub php_ini: Option<PathBuf>,

    /// Load no php.ini file.
    #[arg(short = 'n', long)]
    pub no_php_ini: bool,

    /// INI entry `name=value`. Repeatable.
    #[arg(short = 'd', long = "define", value_name = "NAME=VALUE")]
    pub defines: Vec<String>,

    /// Address serving the Prometheus metrics on `/metrics`: `host:port` or `unix:/path`.
    #[arg(long, value_name = "ADDRESS")]
    pub metrics_listen: Option<ListenAddr>,

    /// Record OpenTelemetry traces of the PHP requests, exported with OTLP over HTTP as the
    /// `OTEL_*` variables configure it (`OTEL_EXPORTER_OTLP_ENDPOINT`...).
    #[arg(long)]
    pub trace: bool,

    /// A PHP function with a span of its own in the traces, in addition to the default ones:
    /// `function`, `Class::method` or `Class::*`. Repeatable.
    #[arg(long, value_name = "FUNCTION")]
    pub trace_function: Vec<String>,

    /// Only the functions of `--trace-function` get a span, not the default ones.
    #[arg(long)]
    pub no_default_trace_functions: bool,

    /// The ratio of the requests to a host and a path whose trace is recorded, instead of
    /// `OTEL_TRACES_SAMPLER`: `[HOST]/PATH=RATIO`, `HOST` a name or `*.domain`, `PATH` a path or a
    /// prefix ending with `*`, `RATIO` from 0 to 1. The first that matches applies. A request with
    /// the trace of its client (`traceparent`) follows it. Repeatable.
    #[arg(long, value_name = "RULE")]
    pub trace_sample: Vec<hyperphp_tower::otel::SampleRule>,

    /// A query parameter whose value the traces do not have (`REDACTED` in `url.query`), as a
    /// token: in addition to the ones of the OpenTelemetry conventions (`sig`, `Signature`...).
    /// Repeatable.
    #[arg(long, value_name = "NAME")]
    pub trace_redact_query: Vec<String>,

    /// Sample the stacks of the PHP requests, 101 times a second, and send them to the continuous
    /// profiling of the Sentry project of `SENTRY_DSN` (with `SENTRY_RELEASE` and
    /// `SENTRY_ENVIRONMENT`). With `--trace`, the spans of PHP link to their samples.
    #[arg(long)]
    pub profile: bool,

    /// Send the logs with OTLP, as `--trace` does with the traces: what PHP writes to
    /// `php://stderr` (Monolog) and the errors it logs, linked to the trace of their request, and the
    /// logs of the server.
    #[arg(long)]
    pub export_logs: bool,

    /// Send the metrics of the requests with OTLP, every `OTEL_METRIC_EXPORT_INTERVAL` (60 s):
    /// their duration by route and status, as the conventions of OpenTelemetry name them, the
    /// requests in flight, the wait for a worker and the workers busy. Every request counts,
    /// whether its trace is sampled or not.
    #[arg(long)]
    pub export_metrics: bool,

    /// Time given to in flight requests on a graceful stop.
    #[arg(long, value_parser = parse_duration, default_value = "30s")]
    pub shutdown_timeout: Duration,

    /// Log the debug messages.
    #[arg(long)]
    pub debug: bool,
}

impl Config {
    pub fn workers(&self) -> usize {
        self.workers.unwrap_or_else(|| cpus() * 2).max(1)
    }

    pub fn io_threads(&self) -> usize {
        self.io_threads.unwrap_or_else(cpus).max(1)
    }
}

pub fn cpus() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

fn parse_duration(value: &str) -> Result<Duration, String> {
    let (number, unit) = value
        .find(|c: char| !c.is_ascii_digit())
        .map_or((value, "s"), |at| value.split_at(at));
    let number: u64 = number.parse().map_err(|_| format!("invalid duration `{value}`"))?;

    match unit {
        "ms" => Ok(Duration::from_millis(number)),
        "s" => Ok(Duration::from_secs(number)),
        "m" => Ok(Duration::from_secs(number * 60)),
        _ => Err(format!("invalid duration unit in `{value}`, use ms, s or m")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("250ms"), Ok(Duration::from_millis(250)));
        assert_eq!(parse_duration("2m"), Ok(Duration::from_secs(120)));
        assert!(parse_duration("2h").is_err());
        assert!(parse_duration("s").is_err());
    }
}
