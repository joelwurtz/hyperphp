mod config;
mod http;
mod instance;
mod ipc;
mod listener;
mod php;
mod process;
mod server;
mod signals;
mod zygote;

use std::{process::ExitCode, sync::Arc};

use clap::Parser;
use nix::sys::signal::Signal;
use tracing_subscriber::EnvFilter;

use crate::{
    config::{Config, Mode},
    http::Dispatch,
    instance::Backend,
    listener::Listener,
    php::{
        engine::Engine,
        worker::{self, WorkerOptions},
    },
    process::Pool,
};

fn main() -> ExitCode {
    raise_open_files_limit();

    let config = Config::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new(if config.debug { "debug" } else { "info" })),
        )
        .init();

    let mode = match config.mode {
        Mode::Auto if ext_php_rs::PHP_ZTS => Mode::Threads,
        Mode::Auto => Mode::Process,
        Mode::Threads if !ext_php_rs::PHP_ZTS => {
            tracing::error!("`threads` mode needs a thread safe (ZTS) PHP, use `process` mode");
            return ExitCode::FAILURE;
        }
        mode => mode,
    };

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

    if let Some(fd) = zygote::fd_from_env() {
        return zygote::run(&config, &root, fd);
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

    // Before any thread starts, so that every thread inherits the mask.
    let mut blocked = vec![Signal::SIGHUP, Signal::SIGCHLD];
    blocked.extend(signals::STOP);
    let waited = signals::block(&blocked);
    signals::block(&signals::PHP_TIMERS);

    let addresses = config
        .listen
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    if mode == Mode::Threads {
        let engine = match Engine::start(&config) {
            Ok(engine) => engine,
            Err(err) => {
                tracing::error!("{err}");
                return ExitCode::FAILURE;
            }
        };

        let options = Arc::new(WorkerOptions {
            script: instance::worker_script(&config, &root),
        });
        let (jobs, queue) = flume::bounded(config.queue_size);
        let threads = match worker::spawn(config.workers(), &queue, &options) {
            Ok(threads) => threads,
            Err(err) => {
                tracing::error!("cannot start the PHP threads: {err}");
                return ExitCode::FAILURE;
            }
        };
        drop(queue);
        let backend = Backend {
            dispatch: Dispatch::Local(jobs),
            threads,
            reload: Box::new(|| tracing::warn!("`SIGHUP` only reloads the worker processes of `process` mode")),
        };

        tracing::info!(
            "listening on {addresses}, {} PHP threads, {} HTTP threads",
            config.workers(),
            config.io_threads()
        );
        let code = instance::run(&config, &root, &listeners, config.io_threads(), &waited, backend);
        engine.shutdown();

        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }

    let pool = match Pool::start(config.workers(), config.io_threads(), config.queue_timeout) {
        Ok(pool) => pool,
        Err(err) => {
            tracing::error!("cannot start the zygote process: {err}");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(
        "listening on {addresses}, {} PHP worker processes, {} HTTP threads",
        config.workers(),
        config.io_threads()
    );
    let backend = Backend {
        dispatch: Dispatch::Remote(pool.clone()),
        threads: Vec::new(),
        reload: Box::new({
            let pool = pool.clone();
            move || pool.reload()
        }),
    };
    let code = instance::run(&config, &root, &listeners, config.io_threads(), &waited, backend);
    pool.stop(config.shutdown_timeout);

    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// The worker processes have a socket with each HTTP thread: lift the soft limit of open files to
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
