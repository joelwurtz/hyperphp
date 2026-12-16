//! PHP threads in this process, taking the requests from one bounded queue. Needs a thread safe
//! (ZTS) PHP.

use std::{sync::Arc, thread::JoinHandle};

use ext_php_rs::embed::PhpThreadGuard;
use parking_lot::Mutex;

use crate::{
    engine::{Engine, EngineConfig, EngineError},
    request::Job,
    worker::{self, JobSource, WorkerOptions},
};

/// PHP threads, started with their engine.
pub struct ThreadPool {
    jobs: Mutex<Option<flume::Sender<Job>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    engine: Mutex<Option<Engine>>,
}

impl ThreadPool {
    /// Starts PHP, then `workers` PHP threads that take the requests from a queue of
    /// `queue_size` requests.
    pub fn start(
        engine: &EngineConfig,
        workers: usize,
        queue_size: usize,
        options: WorkerOptions,
    ) -> Result<Self, EngineError> {
        let engine = Engine::start(engine)?;
        let (jobs, queue) = flume::bounded::<Job>(queue_size.max(1));
        let queue: Arc<dyn JobSource> = Arc::new(queue);
        let options = Arc::new(options);

        let threads = (0..workers.max(1))
            .map(|id| {
                let queue = queue.clone();
                let options = options.clone();

                std::thread::Builder::new().name(format!("php-{id}")).spawn(move || {
                    let _thread = PhpThreadGuard::new();
                    worker::work(&queue, &options);
                })
            })
            .collect::<std::io::Result<Vec<_>>>();

        let threads = match threads {
            Ok(threads) => threads,
            Err(err) => {
                tracing::error!("cannot start the PHP threads: {err}");
                engine.shutdown();
                return Err(EngineError::Startup);
            }
        };

        Ok(Self {
            jobs: Mutex::new(Some(jobs)),
            threads: Mutex::new(threads),
            engine: Mutex::new(Some(engine)),
        })
    }

    /// The queue of the PHP threads, `None` once the pool stopped.
    pub fn sender(&self) -> Option<flume::Sender<Job>> {
        self.jobs.lock().clone()
    }

    /// Stops the PHP threads once the queue is empty, then PHP. The senders taken with
    /// [`sender`](Self::sender) must be gone.
    pub fn shutdown(&self) {
        drop(self.jobs.lock().take());
        for thread in std::mem::take(&mut *self.threads.lock()) {
            let _ = thread.join();
        }
        if let Some(engine) = self.engine.lock().take() {
            engine.shutdown();
        }
    }
}
