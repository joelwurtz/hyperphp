//! PHP threads in this process, taking the requests from one bounded queue. Needs a thread safe
//! (ZTS) PHP.

use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
};

use ext_php_rs::sapi::PhpThreadGuard;
use parking_lot::Mutex;

use crate::{
    engine::{Engine, EngineConfig, EngineError},
    request::Job,
    sapi::Context,
    worker::{self, JobSource, PoolStats, WorkerOptions},
};

/// PHP threads, started with their engine.
pub struct ThreadPool {
    jobs: Mutex<Option<flume::Sender<Job>>>,
    queue: Arc<Queue>,
    workers: usize,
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
        let queue = Arc::new(Queue {
            jobs: queue,
            busy: AtomicUsize::new(0),
            ready: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
        });
        let options = Arc::new(options);
        let workers = workers.max(1);

        let threads = (0..workers)
            .map(|id| {
                let counters = queue.clone();
                let queue: Arc<dyn JobSource> = queue.clone();
                let options = options.clone();

                std::thread::Builder::new().name(format!("php-{id}")).spawn(move || {
                    let _thread = PhpThreadGuard::new();
                    worker::work(&queue, &options);
                    if READY.get() {
                        counters.ready.fetch_sub(1, Ordering::Relaxed);
                    }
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
            queue,
            workers,
            threads: Mutex::new(threads),
            engine: Mutex::new(Some(engine)),
        })
    }

    /// The queue of the PHP threads, `None` once the pool stopped.
    pub fn sender(&self) -> Option<flume::Sender<Job>> {
        self.jobs.lock().clone()
    }

    pub fn stats(&self) -> PoolStats {
        PoolStats {
            workers: self.workers,
            busy: self.queue.busy.load(Ordering::Relaxed),
            queued: self.queue.jobs.len(),
            ready: self.queue.ready.load(Ordering::Relaxed),
        }
    }

    /// The worker scripts end after their request, and start again: they load the PHP code again.
    /// The scripts of the requests compile again as the opcache sees them change
    /// (`opcache.validate_timestamps`).
    pub fn reload(&self) {
        self.queue.generation.fetch_add(1, Ordering::Relaxed);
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

/// The queue of the PHP threads, which counts the threads that run a request, and the ones that
/// waited for one.
struct Queue {
    jobs: flume::Receiver<Job>,
    busy: AtomicUsize,
    ready: AtomicUsize,
    /// Bumped by [`ThreadPool::reload`].
    generation: AtomicU64,
}

thread_local! {
    /// This PHP thread took a request and did not ask for the next one yet.
    static BUSY: Cell<bool> = const { Cell::new(false) };
    /// This PHP thread asked for a request: it started, and its worker script booted.
    static READY: Cell<bool> = const { Cell::new(false) };
}

impl JobSource for Queue {
    fn recv(&self) -> Option<Box<Context>> {
        if !READY.replace(true) {
            self.ready.fetch_add(1, Ordering::Relaxed);
        }
        if BUSY.replace(false) {
            self.busy.fetch_sub(1, Ordering::Relaxed);
        }
        let context = JobSource::recv(&self.jobs)?;
        BUSY.set(true);
        self.busy.fetch_add(1, Ordering::Relaxed);
        Some(context)
    }

    fn closed(&self) -> bool {
        JobSource::closed(&self.jobs)
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }
}
