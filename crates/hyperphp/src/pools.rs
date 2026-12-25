//! The pools of PHP workers: each has its own php.ini, worker script and workers, as the pools of
//! php-fpm.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use hyperphp_tower::{Mode, PhpLayer, Pool, PoolStats, metrics::PhpMetrics, otel::TraceConfig};
use prometheus_client::registry::Registry;

use crate::{
    config::{Config, PoolConfig, units::WorkerCount},
    sites::document_root,
};

struct Running {
    pool: Pool,
    worker: Option<PathBuf>,
    queue_timeout: Duration,
}

/// The pools of the server, running.
pub struct Pools(Vec<Running>);

/// What serves the PHP requests of the sites of a pool.
pub struct PhpPool {
    pub name: String,
    pub layer: PhpLayer<()>,
    /// The script every request goes to, in worker mode.
    pub worker: Option<PathBuf>,
}

impl Pools {
    pub fn start(config: &Config, mode: Mode) -> Result<Self, String> {
        if mode == Mode::Threads && config.pools.len() > 1 {
            return Err("PHP threads are one pool, as PHP starts once per process: use `mode: process`".into());
        }
        let mut pools = Self(Vec::with_capacity(config.pools.len()));
        for pool in &config.pools {
            let started = worker_script(config, pool).and_then(|worker| {
                let started = start(config, pool, worker.as_deref(), mode);
                Ok(Running {
                    pool: started.map_err(|err| format!("cannot start the PHP workers: {err}"))?,
                    worker,
                    queue_timeout: pool.queue_timeout,
                })
            });
            match started {
                Ok(running) => pools.0.push(running),
                Err(err) => {
                    pools.shutdown(Duration::ZERO);
                    return Err(match config.pools.len() {
                        1 => err,
                        _ => format!("in the pool {}: {err}", pool.name),
                    });
                }
            }
        }
        Ok(pools)
    }

    /// The layers of the pools, counted in `registry`.
    pub fn layers(&self, config: &Config, registry: Option<&mut Registry>) -> Vec<PhpPool> {
        let pools = self.0.iter().map(|running| running.pool.clone()).collect::<Vec<_>>();
        let mut metrics = registry
            .map(|registry| PhpMetrics::for_pools(registry, &pools))
            .unwrap_or_default()
            .into_iter();

        self.0
            .iter()
            .map(|running| {
                let mut layer = PhpLayer::new(running.pool.clone(), ()).queue_timeout(running.queue_timeout);
                for name in &config.trace_redact_query {
                    layer = layer.redact_query_parameter(name);
                }
                if let Some(metrics) = metrics.next() {
                    layer = layer.metrics(metrics);
                }
                PhpPool {
                    name: running.pool.name().to_owned(),
                    layer,
                    worker: running.worker.clone(),
                }
            })
            .collect()
    }

    /// The calling HTTP thread queues its requests itself, in every pool.
    pub fn attach_current_thread(&self) {
        for running in &self.0 {
            running.pool.attach_current_thread();
        }
    }

    pub fn reload(&self) {
        for running in &self.0 {
            running.pool.reload();
        }
    }

    pub fn stats(&self) -> impl Iterator<Item = (&str, PoolStats)> {
        self.0.iter().map(|running| (running.pool.name(), running.pool.stats()))
    }

    /// Stops the pools together: each has the whole `timeout`.
    pub fn shutdown(&self, timeout: Duration) {
        let Some((first, others)) = self.0.split_first() else {
            return;
        };
        std::thread::scope(|scope| {
            for running in others {
                scope.spawn(|| running.pool.shutdown(timeout));
            }
            // On this thread: PHP threads, always one pool, stop on the thread that started them.
            first.pool.shutdown(timeout);
        });
    }
}

/// The worker script of `pool`, absolute.
fn worker_script(config: &Config, pool: &PoolConfig) -> Result<Option<PathBuf>, String> {
    let Some(worker) = &pool.worker else { return Ok(None) };
    if worker.is_absolute() {
        return Ok(Some(canonical_script(worker)));
    }
    match &config.site.options.root {
        Some(root) => Ok(Some(document_root(root)?.join(worker))),
        None => Err("`--worker` is relative to a document root, and there is none: set `root`".into()),
    }
}

/// `script` with its directory canonical, as the document roots, to find it in them. The script
/// itself may be a link.
fn canonical_script(script: &Path) -> PathBuf {
    match (script.parent().map(Path::canonicalize), script.file_name()) {
        (Some(Ok(directory)), Some(name)) => directory.join(name),
        _ => script.to_path_buf(),
    }
}

/// The document root of the worker script `script` while it boots: the one of the site of the pool
/// it is in, or of its first site.
fn boot_root(config: &Config, pool: &PoolConfig, script: &Path) -> PathBuf {
    let roots = config
        .sites()
        .flat_map(|site| site.all_options())
        .filter(|options| options.php.options.pool.as_ref() == Some(&pool.name))
        .filter_map(|options| document_root(options.root.as_deref()?).ok())
        .collect::<Vec<_>>();
    roots
        .iter()
        .find(|root| script.starts_with(root))
        .or(roots.first())
        .map(PathBuf::as_path)
        .or(script.parent())
        .unwrap_or(script)
        .to_path_buf()
}

fn start(
    config: &Config,
    options: &PoolConfig,
    worker: Option<&Path>,
    mode: Mode,
) -> Result<Pool, hyperphp_tower::PoolError> {
    // The HTTP threads queue their requests themselves.
    let mut pool = Pool::builder()
        .name(&options.name)
        .workers(options.workers())
        .io_threads(0)
        .attached_threads(config.io_threads())
        .queue_size(options.queue_size)
        .max_requests(options.max_requests);
    if let Some(WorkerCount::Range(min, max)) = options.workers {
        pool = pool.autoscale(min, max, options.idle_timeout);
    }
    if let Some(timeout) = options.slowlog {
        pool = pool.slowlog(hyperphp_tower::SlowlogConfig {
            timeout,
            max_frames: options.slowlog_max_frames,
        });
    }
    if let Some(max_memory) = options.max_memory {
        pool = pool.max_memory(max_memory.0);
    }
    if let Some(path) = &options.php_ini {
        pool = pool.php_ini(path);
    }
    if options.no_php_ini {
        pool = pool.no_php_ini();
    }
    for define in &options.defines {
        pool = pool.define(define);
    }
    if let Some(worker) = worker {
        pool = pool.worker_script(boot_root(config, options, worker), worker);
    }
    if config.export_logs {
        pool = pool.export_logs();
    }
    if config.export_metrics {
        pool = pool.export_metrics();
    }
    if config.profile {
        pool = pool.profile();
    }
    if config.trace {
        let mut trace = TraceConfig::default();
        if config.no_default_trace_functions {
            trace.functions.clear();
        }
        trace.functions.extend(config.trace_function.iter().cloned());
        pool = pool.trace(trace);
    }
    pool.start(mode)
}
