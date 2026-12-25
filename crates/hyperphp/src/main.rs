mod access_log;
mod compress;
mod config;
mod files;
mod listener;
mod metrics;
mod pipeline;
mod pools;
mod proxy;
mod resolve;
mod router;
mod sendfile;
mod server;
mod signals;
mod sites;
mod tls;
mod watch;

use std::{process::ExitCode, sync::Arc, time::Duration};

use hyperphp_tower::Mode as PoolMode;
use nix::sys::signal::Signal;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    config::{Config, Mode},
    listener::Listener,
    pools::{PhpPool, Pools},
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
        true => match tls::Tls::new(&config) {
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

    let pools = match Pools::start(&config, mode) {
        Ok(pools) => Arc::new(pools),
        Err(err) => {
            tracing::error!("{err}");
            return ExitCode::FAILURE;
        }
    };

    let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut registry = metrics_listener.as_ref().map(|_| {
        let mut registry = prometheus_client::registry::Registry::default();
        metrics::register_info(&mut registry, mode_name(mode));
        registry
    });
    let php = pools.layers(&config, registry.as_mut());
    if let (Some(listener), Some(registry)) = (metrics_listener, registry) {
        let health = metrics::Health {
            pools: pools.clone(),
            stopping: stopping.clone(),
        };
        if let Err(err) = metrics::serve(listener, registry, health) {
            tracing::error!("cannot serve the metrics: {err}");
            pools.shutdown(Duration::ZERO);
            return ExitCode::FAILURE;
        }
    }
    let http = match http_options(&config, &php) {
        Ok(http) => http,
        Err(err) => {
            tracing::error!("{err}");
            pools.shutdown(Duration::ZERO);
            return ExitCode::FAILURE;
        }
    };

    let shutdown = CancellationToken::new();
    let server = Server::start(
        &listeners,
        ServerOptions {
            io_threads: config.io_threads(),
            on_thread_start: {
                let pools = pools.clone();
                Arc::new(move || pools.attach_current_thread())
            },
            header_read_timeout: config.header_read_timeout,
            http,
            tls: tls.as_ref().map(|tls| tls.config.clone()),
            shutdown_timeout: config.shutdown_timeout,
        },
        shutdown.clone(),
    );
    let server = match server {
        Ok(server) => server,
        Err(err) => {
            tracing::error!("cannot start the HTTP server: {err}");
            pools.shutdown(Duration::ZERO);
            return ExitCode::FAILURE;
        }
    };

    if let Some(tls) = &tls
        && !tls.acme.is_empty()
        && let Err(err) = tls::acme::start(tls.acme.clone(), &tls.certificates)
    {
        tracing::error!("{err}");
    }

    if let Some(watch) = &config.watch_config {
        let reloaded = pools.clone();
        if let Err(err) = watch::start(watch, move || reloaded.reload()) {
            tracing::error!("{err}");
            shutdown.cancel();
            server.join();
            pools.shutdown(Duration::ZERO);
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
    let counts = config.pools.iter().map(|pool| {
        let count = match pool.workers {
            Some(config::units::WorkerCount::Range(min, max)) => format!("{min} to {max}"),
            _ => pool.workers().to_string(),
        };
        match config.pools.len() {
            1 => count,
            _ => format!("{} {count}", pool.name),
        }
    });
    tracing::info!(
        "listening on {addresses}, {} {workers}, {} HTTP threads",
        counts.collect::<Vec<_>>().join(" + "),
        config.io_threads()
    );

    loop {
        match signals::wait(&waited, Duration::from_secs(1)) {
            Some(Signal::SIGHUP) => pools.reload(),
            Some(signal) if signals::STOP.contains(&signal) => break,
            _ => {}
        }
    }

    tracing::info!("stopping");
    stopping.store(true, std::sync::atomic::Ordering::Relaxed);
    shutdown.cancel();
    // The PHP workers stop once the HTTP threads stopped sending them requests.
    server.join();
    pools.shutdown(config.shutdown_timeout);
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

fn http_options(config: &Config, pools: &[PhpPool]) -> Result<pipeline::HttpOptions, String> {
    Ok(pipeline::HttpOptions {
        trusted_proxies: config
            .trusted_proxies
            .as_ref()
            .map(proxy::TrustedProxies::new)
            .transpose()?,
        sites: sites::build(config, pools)?,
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
