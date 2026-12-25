mod file;
pub mod log;
pub mod site;
pub mod units;

use std::{path::PathBuf, time::Duration};

use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum, parser::ValueSource};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{access_log::AccessLogConfig, listener::ListenAddr};
use site::{HttpOptions, Merge, PhpOptions, SendfileOptions, Site, SiteOptions, Toggle, Whole};
use units::{ByteSize, parse_duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// `threads` with a thread safe (ZTS) PHP, `process` otherwise.
    Auto,
    /// One process, PHP runs on a pool of threads. Needs a ZTS PHP.
    Threads,
    /// A master process forks the workers, each runs one PHP request at a time, like php-fpm.
    Process,
}

/// A PHP application server: serves HTTP and runs PHP in the same binary.
///
/// The options win over the top of the configuration file, not over its virtual hosts and its
/// routes: `--config`, or the first `hyperphp.yaml`,
/// `.yml`, `.json` or `.toml` found in `./`, `~/.config/hyperphp/` then `/etc/hyperphp/`.
#[derive(Debug, Clone, Parser)]
#[command(name = "hyperphp", version)]
pub struct Config {
    /// The configuration file.
    #[arg(long, value_name = "FILE", conflicts_with = "no_config")]
    pub config: Option<PathBuf>,

    /// Read no configuration file.
    #[arg(long)]
    pub no_config: bool,

    /// Document root.
    #[arg(default_value = ".")]
    pub root: PathBuf,

    /// Address to listen on: `host:port` or `unix:/path/to/socket`. Repeatable.
    #[arg(short, long = "listen", default_value = "127.0.0.1:8080")]
    pub listen: Vec<ListenAddr>,

    #[arg(long, value_enum, default_value_t = Mode::Auto)]
    pub mode: Mode,

    /// PHP workers: threads in `threads` mode, processes otherwise, or `MIN..MAX` to scale between:
    /// more while requests wait, fewer once some are idle. Defaults to twice the number of CPUs.
    #[arg(short, long, value_name = "N|MIN..MAX")]
    pub workers: Option<units::WorkerCount>,

    /// With `--workers MIN..MAX`, a worker that waits for a request longer than this stops, down to
    /// `MIN`.
    #[arg(long, value_parser = parse_duration, default_value = "10s")]
    pub worker_idle_timeout: Duration,

    /// Threads serving the HTTP connections. Defaults to the number of CPUs.
    #[arg(long)]
    pub io_threads: Option<usize>,

    /// Requests a PHP worker serves before it is replaced, `process` mode only (0:
    /// never).
    #[arg(long, default_value_t = 0)]
    pub max_requests: u64,

    /// A PHP worker above this memory after a request is replaced: a worker process above this
    /// private memory (Linux), and in worker mode the worker script, started again, when PHP uses
    /// more (`memory_get_usage()`).
    #[arg(long, value_name = "SIZE")]
    pub max_memory: Option<ByteSize>,

    /// Log the stack of the PHP requests still running after this time, as the slow log of php-fpm,
    /// once per request.
    #[arg(long, value_parser = parse_duration, value_name = "DURATION")]
    pub slowlog: Option<Duration>,

    /// The frames of the stacks of the slow log, from the one running.
    #[arg(long, default_value_t = 50)]
    pub slowlog_max_frames: usize,

    /// Requests waiting for a PHP worker. Above, requests wait for a slot in the queue.
    #[arg(long, default_value_t = 1024)]
    pub queue_size: usize,

    /// Time a request waits for a slot in the queue before a 503.
    #[arg(long, value_parser = parse_duration, default_value = "30s")]
    pub queue_timeout: Duration,

    /// Request bodies up to this size are read before PHP starts, so that a slow client does not
    /// hold a PHP worker. Larger bodies are streamed to PHP.
    #[arg(long, default_value = "1M")]
    pub body_buffer_size: ByteSize,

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

    /// A proxy whose `Forwarded` and `X-Forwarded-For`/`-Proto` headers give the client: an
    /// address or a network, as `10.0.0.0/8`, or `private` for the loopback and private networks.
    /// Repeatable.
    #[arg(long, value_name = "NETWORK")]
    pub trusted_proxy: Vec<String>,

    /// The trusted proxies, from `--trusted-proxy` or the configuration file.
    #[arg(skip)]
    pub trusted_proxies: Option<crate::proxy::TrustedProxiesConfig>,

    /// Compress the responses with brotli or gzip, as the client accepts them, when their type is
    /// worth it (text, JSON, JavaScript, SVG...). A static file with a `.br` or `.gz` next to it
    /// goes as that file.
    #[arg(long)]
    pub compress: bool,

    /// Send the file a PHP response names in `X-Sendfile`, from a directory of `--sendfile-root`
    /// (the document root by default). PHP gets `X-Sendfile-Type: X-Sendfile`, as Symfony's
    /// `BinaryFileResponse` reads it.
    #[arg(long)]
    pub sendfile: bool,

    /// A directory the files of `X-Sendfile` may come from. Repeatable.
    #[arg(long, value_name = "DIRECTORY")]
    pub sendfile_root: Vec<PathBuf>,

    /// Log each request to `stdout`, `stderr` or a file, in the combined log format.
    #[arg(long, value_name = "OUTPUT")]
    pub access_log: Option<String>,

    /// Time a connection has to send the headers of a request.
    #[arg(long, value_parser = parse_duration, default_value = "10s")]
    pub header_read_timeout: Duration,

    /// Load the PHP code again when a file of this directory changes, as `SIGHUP` does: for
    /// development. Repeatable.
    #[arg(long, value_name = "PATH")]
    pub watch: Vec<PathBuf>,

    /// The watched paths, from `--watch` or the configuration file.
    #[arg(skip)]
    pub watch_config: Option<crate::watch::WatchConfig>,

    /// The certificate of the `tls://` listeners, in PEM: the certificate then its chain. Without
    /// one, nor ACME in the configuration file, the server signs one for localhost.
    #[arg(long, value_name = "FILE", requires = "tls_key")]
    pub tls_cert: Option<PathBuf>,

    /// The private key of `--tls-cert`, in PEM.
    #[arg(long, value_name = "FILE", requires = "tls_cert")]
    pub tls_key: Option<PathBuf>,

    /// Log the debug messages.
    #[arg(long)]
    pub debug: bool,

    /// Where the server logs: the `log` section of the configuration file, stderr otherwise.
    #[arg(skip)]
    pub log: Vec<log::LogOutput>,

    /// The site of the requests no virtual host takes: the options, over the top of the
    /// configuration file.
    #[arg(skip)]
    pub site: Site,

    #[arg(skip)]
    pub virtual_hosts: Vec<Site>,

    /// The PHP workers: the options, over the pools of the configuration file.
    #[arg(skip)]
    pub pools: Vec<PoolConfig>,

    /// The configuration file read, and the keys of it the server does not know.
    #[arg(skip)]
    pub file: Option<(PathBuf, Vec<String>)>,
}

/// A pool of PHP workers.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    pub name: String,
    pub workers: Option<units::WorkerCount>,
    pub idle_timeout: Duration,
    pub max_requests: u64,
    pub max_memory: Option<ByteSize>,
    pub slowlog: Option<Duration>,
    pub slowlog_max_frames: usize,
    pub queue_size: usize,
    pub queue_timeout: Duration,
    /// Absolute, or relative to the document root when an option gives it.
    pub worker: Option<PathBuf>,
    pub php_ini: Option<PathBuf>,
    pub no_php_ini: bool,
    pub defines: Vec<String>,
}

impl PoolConfig {
    /// The workers at the start.
    pub fn workers(&self) -> usize {
        match self.workers {
            Some(units::WorkerCount::Fixed(n)) => n,
            Some(units::WorkerCount::Range(min, _)) => min,
            None => cpus() * 2,
        }
        .max(1)
    }
}

impl Config {
    /// The default site, then the virtual hosts.
    pub fn sites(&self) -> impl Iterator<Item = &Site> {
        std::iter::once(&self.site).chain(&self.virtual_hosts)
    }

    pub fn io_threads(&self) -> usize {
        self.io_threads.unwrap_or_else(cpus).max(1)
    }
}

pub fn cpus() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

impl Config {
    /// The options, over the configuration file.
    pub fn load() -> Result<Self, String> {
        let matches = Self::command().get_matches();
        let mut config = Self::from_arg_matches(&matches).map_err(|err| err.to_string())?;
        let path = match config.no_config {
            true => None,
            false => file::find(config.config.as_deref())?,
        };
        let given = |id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);
        match path {
            Some(path) => {
                let (file, ignored) = file::read(&path)?;
                // `hyperphp.yaml` alone has an empty parent: the current directory.
                let base = path.parent().filter(|base| !base.as_os_str().is_empty());
                let base = base.unwrap_or(std::path::Path::new("."));
                config.merge(file, base, given)?;
                config.file = Some((path, ignored));
            }
            None => config.merge(file::FileConfig::default(), std::path::Path::new("."), given)?,
        }
        config.options();
        Ok(config)
    }

    /// The options of a site among the ones of the command line, when `take` accepts them.
    fn site_options(&self, take: impl Fn(&str) -> bool) -> SiteOptions {
        fn switch<T>(on: bool, options: T) -> Toggle<T> {
            Toggle {
                enabled: on.then_some(true),
                options,
            }
        }
        let sendfile_roots =
            (take("sendfile_root") && !self.sendfile_root.is_empty()).then(|| self.sendfile_root.clone());
        let access_log = self.access_log.as_deref().filter(|_| take("access_log"));

        SiteOptions {
            root: take("root").then(|| self.root.clone()),
            php: Toggle {
                enabled: None,
                options: PhpOptions {
                    pool: None,
                    index: take("index").then(|| self.index.clone()),
                    fallback: take("fallback").then(|| self.fallback.clone()),
                },
            },
            http: HttpOptions {
                compress: switch(self.compress && take("compress"), Whole(None)),
                sendfile: switch(
                    (self.sendfile && take("sendfile")) || sendfile_roots.is_some(),
                    SendfileOptions {
                        header: None,
                        roots: sendfile_roots,
                    },
                ),
                body_buffer_size: take("body_buffer_size").then_some(self.body_buffer_size),
            },
            headers: Default::default(),
            access_log: switch(
                access_log.is_some(),
                Whole(access_log.map(AccessLogConfig::from_option)),
            ),
        }
    }

    /// What the options set over the sections of the file.
    fn options(&mut self) {
        if let (Some(cert), Some(key)) = (&self.tls_cert, &self.tls_key) {
            self.site.certificate.file = Some(units::OneOrMany::One(crate::tls::FileCertificate {
                key: key.clone(),
                certificates: units::OneOrMany::One(cert.clone()),
            }));
        }
        if !self.watch.is_empty() {
            self.watch_config.get_or_insert_default().paths = self.watch.clone();
        }
        if !self.trusted_proxy.is_empty() {
            let ips = self
                .trusted_proxy
                .iter()
                .filter(|ip| *ip != "private")
                .cloned()
                .collect();
            self.trusted_proxies.get_or_insert_default().ips = ips;
        }
    }

    /// The pool `name`: `file`, under the options `given`, over the defaults of the others.
    fn pool(
        &self,
        name: String,
        file: file::Pool,
        given: &impl Fn(&str) -> bool,
        path: &impl Fn(PathBuf) -> PathBuf,
    ) -> Result<PoolConfig, String> {
        macro_rules! option {
            ($id:ident, $value:expr) => {
                match $value {
                    Some(value) if !given(stringify!($id)) => value.into(),
                    _ => self.$id.clone(),
                }
            };
        }
        let (mut php_ini, mut no_php_ini) = (self.php_ini.clone(), self.no_php_ini);
        if !given("php_ini") && !given("no_php_ini") {
            match file.php_ini {
                Some(file::PhpIni::None(false)) => no_php_ini = true,
                Some(file::PhpIni::None(true)) => return Err("`php_ini` is a path or `false`".into()),
                Some(file::PhpIni::Path(ini)) => php_ini = Some(path(ini)),
                None => {}
            }
        }
        // The options win: they come after.
        let mut defines = file
            .ini
            .iter()
            .map(|(name, value)| format!("{name}={}", value.to_ini()))
            .collect::<Vec<_>>();
        defines.extend_from_slice(&self.defines);
        let slowlog = file.slowlog.unwrap_or_default();

        Ok(PoolConfig {
            name,
            workers: option!(workers, file.workers),
            idle_timeout: option!(worker_idle_timeout, file.idle_timeout),
            max_requests: option!(max_requests, file.max_requests),
            max_memory: option!(max_memory, file.max_memory),
            slowlog: option!(slowlog, slowlog.timeout),
            slowlog_max_frames: option!(slowlog_max_frames, slowlog.max_frames),
            queue_size: option!(queue_size, file.queue.size),
            queue_timeout: option!(queue_timeout, file.queue.timeout),
            worker: option!(worker, file.worker.map(path)),
            php_ini,
            no_php_ini,
            defines,
        })
    }

    /// Gives the only pool to the sites that name none, and checks the ones they name.
    fn choose_pools(&mut self) -> Result<(), String> {
        let names = self.pools.iter().map(|pool| pool.name.clone()).collect::<Vec<_>>();
        for site in std::iter::once(&mut self.site).chain(&mut self.virtual_hosts) {
            let domain = site
                .domains
                .first()
                .map_or("the default site", |domain| domain)
                .to_owned();
            for options in site.all_options_mut() {
                let served = options.root.is_some() && options.php.enabled != Some(false);
                match (&options.php.options.pool, names.as_slice()) {
                    (Some(name), _) if names.contains(name) => {}
                    (Some(name), _) => {
                        return Err(format!("the pool `{name}` of a `php` section is not in `pools`"));
                    }
                    (None, [only]) => options.php.options.pool = Some(only.clone()),
                    (None, _) if served => {
                        return Err(format!("in {domain}: several `pools`, and no `php.pool` to choose one"));
                    }
                    (None, _) => {}
                }
            }
        }
        Ok(())
    }

    /// Takes what `file` sets, unless an option `given` sets it. Its paths are relative to `base`.
    fn merge(
        &mut self,
        file: file::FileConfig,
        base: &std::path::Path,
        given: impl Fn(&str) -> bool,
    ) -> Result<(), String> {
        macro_rules! take {
            ($id:ident, $value:expr) => {
                if !given(stringify!($id))
                    && let Some(value) = $value
                {
                    self.$id = value.into();
                }
            };
        }
        let base = std::path::absolute(base).map_err(|err| format!("cannot find {}: {err}", base.display()))?;
        let path = |p: PathBuf| if p.is_relative() { base.join(p) } else { p };

        let mut options = SiteOptions {
            root: file.root,
            php: file.php,
            http: file.http,
            headers: file.headers,
            access_log: file.access_log,
        };
        options.rebase(&path);
        let mut defaults = self.site_options(|id| !given(id));
        if !file.virtual_hosts.is_empty() {
            // The current directory is not what the other domains ask for.
            defaults.root = None;
        }
        let options = self.site_options(&given).over(&options.over(&defaults));
        self.site = Site::new(options, file.certificate, file.routes, &path);
        self.virtual_hosts = file
            .virtual_hosts
            .into_iter()
            .map(|host| Site::virtual_host(host, &self.site, &path))
            .collect();

        let mut pools = file.pools;
        if pools.is_empty() {
            pools.insert("default".into(), file::Pool::default());
        }
        if pools.len() > 1 && given("worker") {
            return Err("`--worker` is for one pool: set the `worker` of each of `pools`".into());
        }
        self.pools = pools
            .into_iter()
            .map(|(name, pool)| self.pool(name, pool, &given, &path))
            .collect::<Result<_, _>>()?;
        self.choose_pools()?;

        take!(listen, file.listen);
        take!(mode, file.mode);
        take!(io_threads, file.io_threads.map(Some));
        take!(header_read_timeout, file.header_read_timeout);
        self.trusted_proxies = file.trusted_proxies;
        take!(metrics_listen, file.metrics.map(|m| Some(m.listen)));
        take!(shutdown_timeout, file.shutdown_timeout);
        self.watch_config = file.watch.map(|watch| {
            let mut watch = watch.into_config();
            watch.paths = watch.paths.into_iter().map(path).collect();
            watch
        });
        self.debug |= file.debug.unwrap_or(false);

        match file.telemetry.trace {
            Some(file::Trace::Enabled(enabled)) => self.trace |= enabled,
            Some(file::Trace::Options(options)) => {
                self.trace = true;
                if options.default_functions == Some(false) {
                    self.no_default_trace_functions = true;
                }
                let mut functions = options.functions;
                functions.append(&mut self.trace_function);
                self.trace_function = functions;
                take!(trace_sample, (!options.sample.is_empty()).then_some(options.sample));
                self.trace_redact_query.extend(options.redact_query);
            }
            None => {}
        }
        self.export_logs |= file.telemetry.logs.unwrap_or(false);
        self.export_metrics |= file.telemetry.metrics.unwrap_or(false);
        self.profile |= file.telemetry.profile.unwrap_or(false);

        self.log = file
            .log
            .into_iter()
            .map(|mut output| {
                output.path = output.path.map(path);
                output
            })
            .collect();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn the_examples_are_valid() {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/config");
        let mut count = 0;
        for example in std::fs::read_dir(&examples).unwrap() {
            let path = example.unwrap().path();
            let (file, ignored) = file::read(&path).unwrap();
            assert!(ignored.is_empty(), "{}: unknown keys {ignored:?}", path.display());

            let mut config = Config::parse_from(["hyperphp"]);
            config
                .merge(file, &examples, |_| false)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            count += 1;
        }
        assert!(count > 0);
    }

    /// `config.schema.json`, for the editors: written again with `UPDATE_SCHEMA=1`.
    #[test]
    fn the_schema_is_up_to_date() {
        let mut generator = schemars::SchemaGenerator::default();
        let mut schema = generator.root_schema_for::<file::FileConfig>();
        schema.insert("title".into(), "The configuration of hyperphp".into());
        schemars::transform::transform_subschemas(&mut accept_variables, &mut schema);
        let schema = serde_json::to_string_pretty(&schema).unwrap() + "\n";

        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.schema.json");
        if std::env::var_os("UPDATE_SCHEMA").is_some() {
            std::fs::write(&path, &schema).unwrap();
        }
        assert!(
            std::fs::read_to_string(&path).is_ok_and(|current| current == schema),
            "config.schema.json is not the one of the configuration: run the tests with UPDATE_SCHEMA=1"
        );
    }

    /// A `${VARIABLE}` is a string until the server replaces it, also for a number or a boolean.
    fn accept_variables(schema: &mut schemars::Schema) {
        schemars::transform::transform_subschemas(&mut accept_variables, schema);
        let Some(types) = schema.get("type") else { return };
        let mut types = types.as_array().cloned().unwrap_or_else(|| vec![types.clone()]);
        let scalar = types.iter().any(|t| t == "boolean" || t == "integer" || t == "number");
        if scalar && !types.iter().any(|t| t == "string") {
            types.push("string".into());
            schema.insert("type".into(), types.into());
            schema.insert("pattern".into(), r"\$\{".into());
        }
    }
}
