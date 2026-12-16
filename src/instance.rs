//! The server: the HTTP threads, one queue of PHP requests, and the workers that take them. In
//! `threads` mode the workers are PHP threads, in `process` mode proxies to worker processes.

use std::{path::Path, sync::Arc, thread::JoinHandle, time::Duration};

use nix::sys::signal::{SigSet, Signal};
use tokio_util::sync::CancellationToken;

use crate::{
    config::Config,
    http::{App, Dispatch, resolve::Resolver},
    listener::Listener,
    php::worker::WorkerScript,
    server::{Server, ServerOptions},
    signals,
};

/// The PHP workers.
pub struct Backend {
    pub dispatch: Dispatch,
    /// Threads that stop once `dispatch` is dropped.
    pub threads: Vec<JoinHandle<()>>,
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
    let Backend {
        dispatch,
        threads,
        reload,
    } = backend;

    let app = Arc::new(App {
        resolver: Resolver::new(root.to_path_buf(), config.index.clone(), Some(config.fallback.clone())),
        document_root: root.to_string_lossy().into_owned(),
        dispatch,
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
            Some(Signal::SIGHUP) => reload(),
            Some(signal) if signals::STOP.contains(&signal) => break,
            _ => {}
        }
    }

    tracing::info!("stopping");
    shutdown.cancel();
    // The PHP threads stop once the HTTP threads, and thus the senders of their queue, are gone.
    server.join();

    for thread in threads {
        let _ = thread.join();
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
