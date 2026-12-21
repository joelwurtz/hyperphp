mod access_log;
mod compress;
mod config;
mod files;
mod listener;
mod metrics;
mod pipeline;
mod proxy;
mod resolve;
mod sendfile;
mod server;
mod signals;
mod tls;
mod watch;

use std::{process::ExitCode, time::Duration};

use hyperphp_tower::{Mode as PoolMode, PhpLayer, Pool, otel::TraceConfig};
use nix::sys::signal::Signal;
use tokio_util::sync::CancellationToken;
use tower::Layer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    config::{Config, Mode},
    files::StaticFiles,
    listener::Listener,
    resolve::Routes,
    server::{Server, ServerOptions},
};

fn main() -> ExitCode {
    raise_open_files_limit();

    let config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("hyperphp: {err}");
            return ExitCode::FAILURE;
        }
    };

    let outputs = if config.log.is_empty() {
        vec![config::log::LogOutput::default()]
    } else {
        config.log.clone()
    };
    let layers = match outputs
        .iter()
        .map(|output| output.layer(config.debug))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(layers) => layers,
        Err(err) => {
            eprintln!("hyperphp: {err}");
            return ExitCode::FAILURE;
        }
    };
    tracing_subscriber::registry()
        .with(layers)
        // In the worker processes too: each one starts its exporter after the fork.
        .with(config.export_logs.then(hyperphp_tower::otel::log_layer))
        .init();

    // The zygote of the worker processes is this binary started again: it stops here.
    #[cfg(feature = "process")]
    hyperphp_tower::run_zygote_if_needed();

    if let Some((path, ignored)) = &config.file {
        tracing::info!("configuration read from {}", path.display());
        for key in ignored {
            tracing::warn!(
                "unknown key `{key}` in the configuration {}, is it a typo?",
                path.display()
            );
        }
    }

    let mode = match config.mode {
        Mode::Auto if cfg!(feature = "threads") => PoolMode::Threads,
        Mode::Auto | Mode::Process => PoolMode::Process,
        Mode::Threads => PoolMode::Threads,
    };
    let built = match mode {
        PoolMode::Threads => cfg!(feature = "threads"),
        PoolMode::Process => cfg!(feature = "process"),
    };
    if !built {
        let name = mode_name(mode);
        tracing::error!("this binary is built without `{name}` mode: build it with `--features {name}`");
        return ExitCode::FAILURE;
    }

    let root = match config.root.canonicalize() {
        Ok(root) if root.is_dir() => root,
        Ok(root) => {
            tracing::error!("the document root {} is not a directory", root.display());
            return ExitCode::FAILURE;
        }
        Err(err) => {
            tracing::error!("cannot open the document root {}: {err}", config.root.display());
            return ExitCode::FAILURE;
        }
    };

    let mut listeners = Vec::with_capacity(config.listen.len());
    for addr in &config.listen {
        match Listener::bind(addr) {
            Ok(listener) => listeners.push(listener),
            Err(err) => {
                tracing::error!("cannot listen on {addr}: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    // Before the pool and the threads: a certificate that cannot be read stops the start.
    let tls = match config
        .listen
        .iter()
        .any(|addr| matches!(addr, listener::ListenAddr::Tls(_)))
    {
        true => match tls::Tls::new(&config.tls_config) {
            Ok(tls) => Some(tls),
            Err(err) => {
                tracing::error!("{err}");
                return ExitCode::FAILURE;
            }
        },
        false => None,
    };

    let metrics_listener = match config.metrics_listen.as_ref().map(Listener::bind).transpose() {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!("cannot listen for the metrics: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Before any thread starts, so that every thread inherits the mask.
    let mut blocked = vec![Signal::SIGHUP, Signal::SIGCHLD];
    blocked.extend(signals::STOP);
    let waited = signals::block(&blocked);
    hyperphp_tower::block_php_timers();

    // Before the pool: its spans go to the exporter of the process.
    let tracer = match config
        .trace
        .then(|| hyperphp_tower::otel::install(config.trace_sample.clone()))
        .transpose()
    {
        Ok(tracer) => tracer,
        Err(err) => {
            tracing::error!("cannot export the traces: {err}");
            return ExitCode::FAILURE;
        }
    };

    let logger = match config.export_logs.then(hyperphp_tower::otel::install_logs).transpose() {
        Ok(logger) => logger,
        Err(err) => {
            tracing::error!("cannot export the logs: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Before the layer: it takes the meter provider of the process.
    let meter = match config
        .export_metrics
        .then(hyperphp_tower::otel::install_metrics)
        .transpose()
    {
        Ok(meter) => meter,
        Err(err) => {
            tracing::error!("cannot export the metrics: {err}");
            return ExitCode::FAILURE;
        }
    };

    if config.profile
        && let Err(err) = hyperphp_tower::otel::profile::Dsn::from_env()
    {
        tracing::error!("cannot export the profiles: {err} in SENTRY_DSN");
        return ExitCode::FAILURE;
    }
    // PHP threads run in this process, which exports their samples.
    let profiler = match (config.profile && mode == PoolMode::Threads)
        .then(hyperphp_tower::otel::profile::install)
        .transpose()
    {
        Ok(profiler) => profiler,
        Err(err) => {
            tracing::error!("cannot export the profiles: {err}");
            return ExitCode::FAILURE;
        }
    };

    let pool = match start_pool(&config, &root, mode) {
        Ok(pool) => pool,
        Err(err) => {
            tracing::error!("cannot start the PHP workers: {err}");
            return ExitCode::FAILURE;
        }
    };

    let worker = config.worker.as_ref().map(|worker| {
        let filename = root.join(worker);
        let name = filename
            .strip_prefix(&root)
            .map_or_else(|_| String::from("/"), |relative| format!("/{}", relative.display()));
        (filename, name)
    });
    let routes = Routes::new(
        root.clone(),
        config.index.clone(),
        Some(config.fallback.clone()),
        worker,
    );
    let stopping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut php = PhpLayer::new(pool.clone(), routes)
        .body_buffer_size(usize::try_from(config.body_buffer_size.0).unwrap_or(usize::MAX))
        .queue_timeout(config.queue_timeout);
    for name in &config.trace_redact_query {
        php = php.redact_query_parameter(name);
    }
    if let Some(listener) = metrics_listener {
        let mut registry = prometheus_client::registry::Registry::default();
        metrics::register_info(&mut registry, mode_name(mode));
        php = php.metrics(hyperphp_tower::metrics::PhpMetrics::new(&mut registry, &pool));
        let health = metrics::Health {
            pool: pool.clone(),
            stopping: stopping.clone(),
        };
        if let Err(err) = metrics::serve(listener, registry, health) {
            tracing::error!("cannot serve the metrics: {err}");
            pool.shutdown(Duration::ZERO);
            return ExitCode::FAILURE;
        }
    }
    let app = php.layer(StaticFiles::new(&root, config.compress));

    let http = match http_options(&config, &root) {
        Ok(http) => http,
        Err(err) => {
            tracing::error!("{err}");
            pool.shutdown(Duration::ZERO);
            return ExitCode::FAILURE;
        }
    };

    let shutdown = CancellationToken::new();
    let server = Server::start(
        &listeners,
        ServerOptions {
            io_threads: config.io_threads(),
            on_thread_start: {
                let pool = pool.clone();
                std::sync::Arc::new(move || {
                    pool.attach_current_thread();
                })
            },
            header_read_timeout: config.header_read_timeout,
            http,
            tls: tls.as_ref().map(|tls| tls.config.clone()),
            shutdown_timeout: config.shutdown_timeout,
        },
        app,
        shutdown.clone(),
    );
    let server = match server {
        Ok(server) => server,
        Err(err) => {
            tracing::error!("cannot start the HTTP server: {err}");
            pool.shutdown(Duration::ZERO);
            return ExitCode::FAILURE;
        }
    };

    if let (Some(tls), Some(acme)) = (&tls, &config.tls_config.certificate.acme)
        && let Err(err) = tls::acme::start(acme.clone(), tls.certificates.clone())
    {
        tracing::error!("{err}");
    }

    if let Some(watch) = &config.watch_config {
        let reloaded = pool.clone();
        if let Err(err) = watch::start(watch, move || reloaded.reload()) {
            tracing::error!("{err}");
            shutdown.cancel();
            server.join();
            pool.shutdown(Duration::ZERO);
            return ExitCode::FAILURE;
        }
    }

    let addresses = config
        .listen
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let workers = match mode {
        PoolMode::Threads => "PHP threads",
        PoolMode::Process => "PHP worker processes",
    };
    let count = match config.workers {
        Some(config::units::WorkerCount::Range(min, max)) => format!("{min} to {max}"),
        _ => config.workers().to_string(),
    };
    tracing::info!(
        "listening on {addresses}, {count} {workers}, {} HTTP threads",
        config.io_threads()
    );

    loop {
        match signals::wait(&waited, Duration::from_secs(1)) {
            Some(Signal::SIGHUP) => pool.reload(),
            Some(signal) if signals::STOP.contains(&signal) => break,
            _ => {}
        }
    }

    tracing::info!("stopping");
    stopping.store(true, std::sync::atomic::Ordering::Relaxed);
    shutdown.cancel();
    // The PHP workers stop once the HTTP threads stopped sending them requests.
    server.join();
    pool.shutdown(config.shutdown_timeout);
    if let Some(tracer) = tracer {
        let _ = tracer.shutdown();
    }
    if let Some(logger) = logger {
        let _ = logger.shutdown();
    }
    if let Some(meter) = meter {
        let _ = meter.shutdown();
    }
    if let Some(profiler) = profiler {
        profiler.shutdown();
    }

    ExitCode::SUCCESS
}

fn start_pool(config: &Config, root: &std::path::Path, mode: PoolMode) -> Result<Pool, hyperphp_tower::PoolError> {
    // The HTTP threads queue their requests themselves.
    let mut pool = Pool::builder()
        .workers(config.workers())
        .io_threads(0)
        .attached_threads(config.io_threads())
        .queue_size(config.queue_size)
        .max_requests(config.max_requests);
    if let Some(config::units::WorkerCount::Range(min, max)) = config.workers {
        pool = pool.autoscale(min, max, config.worker_idle_timeout);
    }
    if let Some(timeout) = config.slowlog {
        pool = pool.slowlog(hyperphp_tower::SlowlogConfig {
            timeout,
            max_frames: config.slowlog_max_frames,
        });
    }
    if let Some(max_memory) = config.max_memory {
        pool = pool.max_memory(max_memory.0);
    }
    if let Some(path) = &config.php_ini {
        pool = pool.php_ini(path);
    }
    if config.no_php_ini {
        pool = pool.no_php_ini();
    }
    for define in &config.defines {
        pool = pool.define(define);
    }
    if let Some(worker) = &config.worker {
        pool = pool.worker_script(root, worker);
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

fn http_options(config: &Config, root: &std::path::Path) -> Result<pipeline::HttpOptions, String> {
    Ok(pipeline::HttpOptions {
        trusted_proxies: config
            .trusted_proxies
            .as_ref()
            .map(proxy::TrustedProxies::new)
            .transpose()?,
        access_log: config
            .access_log_config
            .as_ref()
            .map(access_log::AccessLog::start)
            .transpose()?,
        compress: config.compress.then_some(config.compress_levels),
        sendfile: config
            .sendfile_config
            .as_ref()
            .map(|sendfile| sendfile::Sendfile::new(sendfile, root))
            .transpose()?,
    })
}

fn mode_name(mode: PoolMode) -> &'static str {
    match mode {
        PoolMode::Threads => "threads",
        PoolMode::Process => "process",
    }
}

/// The worker processes have a socket with each IO thread: lift the soft limit of open files to
/// the hard one, as Go does.
fn raise_open_files_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid `rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return;
    }
    // macOS refuses more than `OPEN_MAX` for an unlimited hard limit.
    limit.rlim_cur = limit
        .rlim_max
        .min(if cfg!(target_os = "macos") { 10240 } else { 1 << 20 });
    // SAFETY: as above.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) };
}
