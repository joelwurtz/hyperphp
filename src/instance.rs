//! The server: the HTTP threads, one queue of PHP requests, and the workers that take them. In
//! `threads` mode the workers are PHP threads, in `process` mode proxies to worker processes.

use std::{io, path::Path, sync::Arc, thread::JoinHandle, time::Duration};

use nix::sys::signal::{SigSet, Signal};
use tokio_util::sync::CancellationToken;

use crate::{
    config::Config,
    http::{App, resolve::Resolver},
    listener::Listener,
    php::{request::Job, worker::WorkerScript},
    server::{Server, ServerOptions},
    signals,
};

/// Starts the workers on the queue. They stop once it closes.
pub type StartWorkers = Box<dyn FnOnce(flume::Receiver<Job>) -> io::Result<Vec<JoinHandle<()>>>>;

/// The workers of the queue.
pub struct Backend {
    pub start: StartWorkers,
    /// Called on `SIGHUP`.
    pub reload: Box<dyn Fn()>,
}

/// Serves until a stop signal. Returns the exit code.
pub fn run(
    config: &Config,
    root: &Path,
    listeners: &[Listener],
    io_threads: usize,
    signals: &SigSet,
    backend: Backend,
) -> i32 {
    let shutdown = CancellationToken::new();
    let (jobs, queue) = flume::bounded(config.queue_size);

    let workers = match (backend.start)(queue) {
        Ok(workers) => workers,
        Err(err) => {
            tracing::error!("cannot start the PHP workers: {err}");
            return 1;
        }
    };

    let app = Arc::new(App {
        resolver: Resolver::new(root.to_path_buf(), config.index.clone(), Some(config.fallback.clone())),
        document_root: root.to_string_lossy().into_owned(),
        jobs,
        worker: worker_script(config, root).map(|w| (w.path, w.name)),
        queue_timeout: config.queue_timeout,
        body_buffer_size: config.body_buffer_size,
    });

    let server = Server::start(
        listeners,
        ServerOptions {
            io_threads,
            header_read_timeout: Duration::from_secs(10),
            shutdown_timeout: config.shutdown_timeout,
        },
        app,
        shutdown.clone(),
    );

    let server = match server {
        Ok(server) => server,
        Err(err) => {
            tracing::error!("cannot start the HTTP server: {err}");
            return 1;
        }
    };

    loop {
        match signals::wait(signals, Duration::from_secs(1)) {
            Some(Signal::SIGHUP) => (backend.reload)(),
            Some(signal) if signals::STOP.contains(&signal) => break,
            _ => {}
        }
    }

    tracing::info!("stopping");
    shutdown.cancel();
    // The workers stop once the HTTP threads, and thus the senders of the queue, are gone.
    server.join();

    for worker in workers {
        let _ = worker.join();
    }

    0
}

pub fn worker_script(config: &Config, root: &Path) -> Option<WorkerScript> {
    let path = config.worker.as_ref()?;
    let filename = root.join(path);
    let name = filename
        .strip_prefix(root)
        .map_or_else(|_| String::from("/"), |relative| format!("/{}", relative.display()));

    Some(WorkerScript {
        filename: std::ffi::CString::new(filename.as_os_str().as_encoded_bytes()).ok()?,
        path: filename,
        name,
        document_root: root.to_string_lossy().into_owned(),
    })
}
