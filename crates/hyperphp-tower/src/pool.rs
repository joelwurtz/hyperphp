use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use http::StatusCode;
use hyperphp_sapi::{
    EngineConfig,
    request::Job,
    worker::{PoolStats, WorkerOptions, WorkerScript},
};

/// The PHP workers of the process: threads or worker processes. Cloning it gives another handle
/// to the same workers.
#[derive(Clone)]
pub struct Pool(Arc<Backend>, Recorded, Arc<str>);

/// What a [`PhpLayer`](crate::PhpLayer) records of the requests of a pool.
#[derive(Debug, Clone, Copy)]
struct Recorded {
    traced: bool,
    metered: bool,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("name", &self.name())
            .field("mode", &self.mode())
            .finish()
    }
}

enum Backend {
    #[cfg(feature = "threads")]
    Threads(hyperphp_sapi::threads::ThreadPool),
    #[cfg(feature = "process")]
    Process(Arc<hyperphp_process::ProcessPool>),
}

/// The way the workers run PHP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// PHP threads in this process (`threads` feature, thread safe PHP).
    Threads,
    /// Worker processes forked from a zygote (`process` feature).
    Process,
}

#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error(transparent)]
    Engine(#[from] hyperphp_sapi::EngineError),
    #[cfg(feature = "process")]
    #[error(transparent)]
    Process(#[from] hyperphp_process::ProcessPoolError),
    #[error("the worker script path has a NUL byte")]
    WorkerScript,
    #[error("the worker script {0} is not a file")]
    WorkerScriptNotFound(PathBuf),
}

/// How the workers start, and what they run.
#[derive(Debug, Clone)]
pub struct PoolBuilder {
    name: String,
    workers: usize,
    engine: EngineConfig,
    worker: Option<(PathBuf, PathBuf)>,
    max_requests: u64,
    max_memory: Option<u64>,
    autoscale: Option<hyperphp_sapi::worker::Autoscale>,
    io_threads: usize,
    attached_threads: usize,
    queue_size: usize,
    export_logs: bool,
    export_metrics: bool,
}

impl Default for PoolBuilder {
    fn default() -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            name: "default".into(),
            workers: cpus * 2,
            engine: EngineConfig::default(),
            worker: None,
            max_requests: 0,
            max_memory: None,
            autoscale: None,
            io_threads: cpus.div_ceil(4),
            attached_threads: 0,
            queue_size: 1024,
            export_logs: false,
            export_metrics: false,
        }
    }
}

impl PoolBuilder {
    /// The name of the pool in the metrics: `default` by default. A process can have several pools
    /// of worker processes, each with its own php.ini and worker script.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// PHP workers. Defaults to twice the number of CPUs.
    pub fn workers(mut self, workers: usize) -> Self {
        self.workers = workers.max(1);
        self
    }

    /// A php.ini file, or the directory of one. By default PHP looks for it as the other SAPIs do.
    pub fn php_ini(mut self, path: impl Into<PathBuf>) -> Self {
        self.engine.php_ini = Some(path.into());
        self
    }

    /// Loads no php.ini file.
    pub fn no_php_ini(mut self) -> Self {
        self.engine.no_php_ini = true;
        self
    }

    /// An INI entry, which wins over the php.ini.
    pub fn ini(mut self, name: &str, value: &str) -> Self {
        self.engine.defines.push(format!("{name}={value}"));
        self
    }

    /// An INI entry `name=value`.
    pub fn define(mut self, define: impl Into<String>) -> Self {
        self.engine.defines.push(define.into());
        self
    }

    /// Worker mode: each worker starts `script` once, which serves the requests in a loop with
    /// `hyperphp_handle_request()`. `script` is in `document_root`, relative to it or absolute.
    pub fn worker_script(mut self, document_root: impl Into<PathBuf>, script: impl AsRef<Path>) -> Self {
        self.worker = Some((document_root.into(), script.as_ref().to_path_buf()));
        self
    }

    /// Requests a worker process serves before it is replaced (0, the default: never).
    pub fn max_requests(mut self, max_requests: u64) -> Self {
        self.max_requests = max_requests;
        self
    }

    /// Between `min` and `max` workers instead of [`workers`](Self::workers): `min` at the start,
    /// more while requests wait and every worker is busy, and a worker that waited for a request
    /// longer than `idle` stops, down to `min`.
    pub fn autoscale(mut self, min: usize, max: usize, idle: Duration) -> Self {
        let min = min.max(1);
        self.autoscale = Some(hyperphp_sapi::worker::Autoscale {
            min,
            max: max.max(min),
            idle,
        });
        self
    }

    /// Logs the stack of the requests still running after `config.timeout`, once per request, at
    /// the level `warn` with the target `hyperphp::slowlog`.
    pub fn slowlog(mut self, config: hyperphp_sapi::slowlog::SlowlogConfig) -> Self {
        self.engine.slowlog = Some(config);
        self
    }

    /// A worker above `bytes` of memory after a request is replaced: a worker process when its
    /// private memory (resident, without the shared pages, Linux only) is above, and in worker
    /// mode the worker script, started again, when the memory PHP uses (`memory_get_usage()`) is.
    pub fn max_memory(mut self, bytes: u64) -> Self {
        self.max_memory = Some(bytes);
        self
    }

    /// Threads relaying the requests to the worker processes. Defaults to a quarter of the CPUs.
    /// 0 with attached threads: they relay every request.
    pub fn io_threads(mut self, io_threads: usize) -> Self {
        self.io_threads = io_threads;
        self
    }

    /// Threads of the program that call [`Pool::attach_current_thread`], as the threads of a server
    /// that each run a tokio `LocalSet`: their requests skip the hop to an IO thread of the pool.
    pub fn attached_threads(mut self, attached_threads: usize) -> Self {
        self.attached_threads = attached_threads;
        self
    }

    /// Requests waiting for a PHP thread. Defaults to 1024.
    pub fn queue_size(mut self, queue_size: usize) -> Self {
        self.queue_size = queue_size.max(1);
        self
    }

    fn options(&self) -> Result<WorkerOptions, PoolError> {
        let script = match &self.worker {
            Some((root, script)) => {
                let path = root.join(script);
                if !path.is_file() {
                    return Err(PoolError::WorkerScriptNotFound(path));
                }
                Some(WorkerScript::new(root, script).ok_or(PoolError::WorkerScript)?)
            }
            None => None,
        };
        Ok(WorkerOptions {
            script,
            max_memory: self.max_memory,
        })
    }

    /// Records the OpenTelemetry traces of the requests (`otel` feature): a [`PhpLayer`](crate::PhpLayer)
    /// gives the workers the span of each request it traces, and they record theirs under it.
    /// The spans go to the tracer provider of each process, as [`otel::install`](crate::otel::install)
    /// sets it.
    #[cfg(feature = "otel")]
    pub fn trace(mut self, config: hyperphp_sapi::TraceConfig) -> Self {
        self.engine.trace = Some(config);
        self
    }

    /// Samples the stacks of the requests for the profiler of Sentry (`otel` feature): each worker
    /// process exports its samples with [`profile::install`](crate::otel::profile::install), to the
    /// project of `SENTRY_DSN`. With PHP threads, call it in this process.
    #[cfg(feature = "otel")]
    pub fn profile(mut self) -> Self {
        self.engine.profile = true;
        self
    }

    /// Exports the logs of the worker processes with OTLP (`otel` feature): each one installs the
    /// exporter of [`otel::install_logs`](crate::otel::install_logs), and its subscriber needs
    /// [`otel::log_layer`](crate::otel::log_layer). PHP threads log through the subscriber of
    /// this process.
    #[cfg(feature = "otel")]
    pub fn export_logs(mut self) -> Self {
        self.export_logs = true;
        self
    }

    /// Records the OpenTelemetry metrics of the requests (`otel` feature): a [`PhpLayer`](crate::PhpLayer)
    /// counts every request, traced or not, with the meter provider of this process, as
    /// [`otel::install_metrics`](crate::otel::install_metrics) sets it. The workers give it the
    /// route of each request, from Symfony or `hyperphp_set_route()`.
    #[cfg(feature = "otel")]
    pub fn export_metrics(mut self) -> Self {
        self.export_metrics = true;
        self.engine.routes = true;
        self
    }

    fn recorded(&self) -> Recorded {
        Recorded {
            traced: self.engine.trace.is_some(),
            metered: self.export_metrics,
        }
    }

    /// Starts PHP and its threads in this process. PHP must be thread safe (ZTS).
    #[cfg(feature = "threads")]
    pub fn start_threads(self) -> Result<Pool, PoolError> {
        let options = self.options()?;
        let pool = hyperphp_sapi::threads::ThreadPool::start(
            &self.engine,
            self.workers,
            self.queue_size,
            options,
            self.autoscale,
        )?;
        Ok(Pool(
            Arc::new(Backend::Threads(pool)),
            self.recorded(),
            self.name.into(),
        ))
    }

    /// Starts the zygote and the worker processes. The binary must call
    /// [`run_zygote_if_needed`](crate::run_zygote_if_needed) at the start of `main`.
    #[cfg(feature = "process")]
    pub fn start_process(self) -> Result<Pool, PoolError> {
        let options = self.options()?;
        let recorded = self.recorded();
        let name = self.name.into();
        let pool = hyperphp_process::ProcessPool::start(hyperphp_process::ProcessPoolConfig {
            workers: self.workers,
            io_threads: self.io_threads,
            attached_threads: self.attached_threads,
            engine: self.engine,
            options,
            max_requests: self.max_requests,
            export_logs: self.export_logs,
            autoscale: self.autoscale,
        })?;
        Ok(Pool(Arc::new(Backend::Process(pool)), recorded, name))
    }

    /// Starts the workers in `mode`.
    pub fn start(self, mode: Mode) -> Result<Pool, PoolError> {
        match mode {
            #[cfg(feature = "threads")]
            Mode::Threads => self.start_threads(),
            #[cfg(feature = "process")]
            Mode::Process => self.start_process(),
            #[allow(unreachable_patterns)]
            _ => panic!("hyperphp-tower is built without the feature of the {mode:?} mode"),
        }
    }
}

impl Pool {
    pub fn builder() -> PoolBuilder {
        PoolBuilder::default()
    }

    /// The name the pool has in the metrics ([`PoolBuilder::name`]).
    pub fn name(&self) -> &str {
        &self.2
    }

    /// The workers record the traces of the requests ([`PoolBuilder::trace`]).
    pub fn traced(&self) -> bool {
        self.1.traced
    }

    /// The requests are counted in the metrics ([`PoolBuilder::export_metrics`]).
    pub fn metered(&self) -> bool {
        self.1.metered
    }

    pub fn mode(&self) -> Mode {
        match &*self.0 {
            #[cfg(feature = "threads")]
            Backend::Threads(_) => Mode::Threads,
            #[cfg(feature = "process")]
            Backend::Process(_) => Mode::Process,
        }
    }

    /// Worker processes: this thread queues its requests and relays their responses itself,
    /// without a hop to an IO thread of the pool. Call it once per thread, from a task of a tokio
    /// `LocalSet` that runs as long as the thread serves requests. `false` once every place of
    /// [`attached_threads`](PoolBuilder::attached_threads) is taken. Does nothing for PHP threads.
    pub fn attach_current_thread(&self) -> bool {
        match &*self.0 {
            #[cfg(feature = "threads")]
            Backend::Threads(_) => true,
            #[cfg(feature = "process")]
            Backend::Process(pool) => pool.attach_current_thread(),
        }
    }

    /// Loads the PHP code again: replaces the worker processes (and reads the php.ini again) once
    /// their requests are done; the PHP threads start their worker script again after their
    /// request, and compile the scripts of the requests as the opcache sees them change.
    pub fn reload(&self) {
        match &*self.0 {
            #[cfg(feature = "threads")]
            Backend::Threads(pool) => pool.reload(),
            #[cfg(feature = "process")]
            Backend::Process(pool) => pool.reload(),
        }
    }

    /// The workers, the ones running a request, and the requests waiting for one.
    pub fn stats(&self) -> PoolStats {
        match &*self.0 {
            #[cfg(feature = "threads")]
            Backend::Threads(pool) => pool.stats(),
            #[cfg(feature = "process")]
            Backend::Process(pool) => pool.stats(),
        }
    }

    /// Takes no more requests, waits for the queued ones at most `timeout`, then stops the
    /// workers and PHP. The server must have stopped sending requests.
    pub fn shutdown(&self, timeout: Duration) {
        match &*self.0 {
            #[cfg(feature = "threads")]
            Backend::Threads(pool) => pool.shutdown(),
            #[cfg(feature = "process")]
            Backend::Process(pool) => pool.stop(timeout),
        }
        let _ = timeout;
    }

    /// Hands `job` to a worker. A request that waits past its deadline gets a 503.
    pub(crate) async fn submit(&self, job: Job) -> Result<(), StatusCode> {
        match &*self.0 {
            #[cfg(feature = "threads")]
            Backend::Threads(pool) => {
                let Some(jobs) = pool.sender() else {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                };
                let deadline = tokio::time::Instant::from_std(job.deadline);
                match tokio::time::timeout_at(deadline, jobs.send_async(job)).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(_)) => Err(StatusCode::SERVICE_UNAVAILABLE),
                    Err(_) => {
                        tracing::warn!("no PHP worker free in time");
                        Err(StatusCode::SERVICE_UNAVAILABLE)
                    }
                }
            }
            #[cfg(feature = "process")]
            Backend::Process(pool) => {
                pool.submit(job);
                Ok(())
            }
        }
    }
}
