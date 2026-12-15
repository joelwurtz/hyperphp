mod config;
mod http;
mod instance;
mod listener;
mod php;
mod process;
mod server;
mod signals;

use std::process::ExitCode;

use clap::Parser;
use nix::sys::signal::Signal;
use tracing_subscriber::EnvFilter;

use crate::{
    config::{Config, Mode},
    instance::InstanceOptions,
    listener::Listener,
    php::engine::Engine,
};

fn main() -> ExitCode {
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

    let engine = match Engine::start(&config) {
        Ok(engine) => engine,
        Err(err) => {
            tracing::error!("{err}");
            return ExitCode::FAILURE;
        }
    };

    let addresses = config
        .listen
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    let code = match mode {
        Mode::Threads => {
            tracing::info!(
                "listening on {addresses}, {} PHP threads, {} HTTP threads",
                config.workers(),
                config.io_threads()
            );
            instance::run(
                &config,
                &root,
                &listeners,
                &InstanceOptions {
                    php_workers: config.workers(),
                    io_threads: config.io_threads(),
                    max_requests: 0,
                    gate: false,
                },
                &waited,
            )
        }
        _ => {
            tracing::info!("listening on {addresses}, {} PHP worker processes", config.workers());
            process::run(&config, &root, &listeners, &engine, &waited)
        }
    };

    engine.shutdown();

    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
