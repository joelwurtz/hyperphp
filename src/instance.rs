//! A server instance: the HTTP threads and the PHP workers of a process. `threads` mode runs one,
//! `process` mode one per worker process, with a single PHP worker.

use std::{
    path::Path,
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use nix::sys::signal::SigSet;
use tokio_util::sync::CancellationToken;

use crate::{
    config::Config,
    http::{App, resolve::Resolver},
    listener::Listener,
    php::worker::{self, WorkerHooks, WorkerScript},
    server::{Server, ServerOptions, gate::Gate},
    signals,
};

pub struct InstanceOptions {
    /// PHP workers on their own threads. With 0, a single worker runs on the calling thread.
    pub php_workers: usize,
    pub io_threads: usize,
    pub max_requests: u64,
    /// Only accept connections while a PHP worker is free, for the processes sharing a socket.
    pub gate: bool,
}

/// Serves until a stop signal, or until a worker served `max_requests`. Returns the exit code.
pub fn run(config: &Config, root: &Path, listeners: &[Listener], options: &InstanceOptions, signals: &SigSet) -> i32 {
    let shutdown = CancellationToken::new();
    let (jobs, queue) = flume::bounded(config.queue_size);

    let hooks = Arc::new(WorkerHooks {
        max_requests: options.max_requests,
        on_max_requests: {
            let shutdown = shutdown.clone();
            Box::new(move || shutdown.cancel())
        },
        served: AtomicU64::new(0),
        worker: worker_script(config, root),
    });

    let php = match options.php_workers {
        0 => Vec::new(),
        count => match worker::spawn(count, queue.clone(), hooks.clone()) {
            Ok(php) => php,
            Err(err) => {
                tracing::error!("cannot start the PHP workers: {err}");
                return 1;
            }
        },
    };

    let app = Arc::new(App {
        resolver: Resolver::new(root.to_path_buf(), config.index.clone(), Some(config.fallback.clone())),
        document_root: root.to_string_lossy().into_owned(),
        jobs,
        worker: hooks.worker.as_ref().map(|w| (w.path.clone(), w.name.clone())),
        gate: options.gate.then(|| Gate::new(options.php_workers.max(1))),
        queue_timeout: config.queue_timeout,
        body_buffer_size: config.body_buffer_size,
    });
    let gate = app.gate.clone();

    let server = Server::start(
        listeners,
        ServerOptions {
            io_threads: options.io_threads,
            header_read_timeout: Duration::from_secs(10),
            shutdown_timeout: config.shutdown_timeout,
        },
        app,
        shutdown.clone(),
        gate,
    );

    let server = match server {
        Ok(server) => server,
        Err(err) => {
            tracing::error!("cannot start the HTTP server: {err}");
            return 1;
        }
    };

    let stop = {
        let signals = *signals;
        let shutdown = shutdown.clone();

        std::thread::Builder::new().name("stop".into()).spawn(move || {
            while !shutdown.is_cancelled() {
                if signals::wait(&signals, Duration::from_millis(200)).is_some_and(|s| signals::STOP.contains(&s)) {
                    break;
                }
            }

            shutdown.cancel();
            // The PHP workers stop once the HTTP threads, and thus the senders of the queue, are
            // gone.
            server.join();
        })
    };

    let stop = match stop {
        Ok(stop) => stop,
        Err(err) => {
            tracing::error!("cannot start the stop thread: {err}");
            return 1;
        }
    };

    if options.php_workers == 0 {
        worker::work(queue.clone(), hooks.clone());
    }
    drop(queue);

    for thread in php {
        let _ = thread.join();
    }
    let _ = stop.join();

    0
}

fn worker_script(config: &Config, root: &Path) -> Option<WorkerScript> {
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
