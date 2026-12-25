//! PHP threads in this process, taking the requests from one bounded queue. Needs a thread safe
//! (ZTS) PHP.

use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use ext_php_rs::sapi::PhpThreadGuard;
use parking_lot::Mutex;

use crate::{
    engine::{Engine, EngineConfig, EngineError},
    request::Job,
    sapi::Context,
    worker::{self, Autoscale, JobSource, PoolStats, WorkerOptions},
};

/// PHP threads, started with their engine.
pub struct ThreadPool {
    jobs: Mutex<Option<flume::Sender<Job>>>,
    shared: Arc<Shared>,
    engine: Mutex<Option<Engine>>,
}

/// What the pool and the thread that scales it share.
struct Shared {
    queue: Arc<Queue>,
    options: Arc<WorkerOptions>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    next_id: AtomicUsize,
}

impl Shared {
    fn spawn(&self) -> std::io::Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let counters = self.queue.clone();
        let queue: Arc<dyn JobSource> = self.queue.clone();
        let options = self.options.clone();

        let thread = std::thread::Builder::new().name(format!("php-{id}")).spawn(move || {
            // SAFETY: the engine started before the pool spawns a thread, and `shutdown` joins the
            // threads before it stops the engine.
            let _thread = unsafe { PhpThreadGuard::new() };
            worker::work(&queue, &options);
            if READY.get() {
                counters.ready.fetch_sub(1, Ordering::Relaxed);
            }
        })?;
        let mut threads = self.threads.lock();
        // The ones that ended, once the pool scaled down.
        threads.retain(|thread| !thread.is_finished());
        threads.push(thread);
        Ok(())
    }
}

impl ThreadPool {
    /// Starts PHP, then `workers` PHP threads that take the requests from a queue of
    /// `queue_size` requests. With `autoscale`, `autoscale.min` threads, and up to `autoscale.max`
    /// while requests wait.
    pub fn start(
        engine: &EngineConfig,
        workers: usize,
        queue_size: usize,
        options: WorkerOptions,
        autoscale: Option<Autoscale>,
    ) -> Result<Self, EngineError> {
        let engine = Engine::start(engine)?;
        let (jobs, queue) = flume::bounded::<Job>(queue_size.max(1));
        let workers = autoscale.map_or(workers, |scale| scale.min).max(1);
        let queue = Arc::new(Queue {
            jobs: queue,
            busy: AtomicUsize::new(0),
            ready: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            threads: AtomicUsize::new(workers),
            autoscale,
        });
        let shared = Arc::new(Shared {
            queue,
            options: Arc::new(options),
            threads: Mutex::new(Vec::new()),
            next_id: AtomicUsize::new(0),
        });

        let started = (0..workers)
            .try_for_each(|_| shared.spawn())
            .and_then(|()| match autoscale {
                Some(scale) => {
                    let shared = shared.clone();
                    std::thread::Builder::new()
                        .name("php-autoscale".into())
                        .spawn(move || scale_up(&shared, scale))
                        .map(drop)
                }
                None => Ok(()),
            });
        if let Err(err) = started {
            tracing::error!("cannot start the PHP threads: {err}");
            engine.shutdown();
            return Err(EngineError::Startup);
        }

        Ok(Self {
            jobs: Mutex::new(Some(jobs)),
            shared,
            engine: Mutex::new(Some(engine)),
        })
    }

    /// The queue of the PHP threads, `None` once the pool stopped.
    pub fn sender(&self) -> Option<flume::Sender<Job>> {
        self.jobs.lock().clone()
    }

    pub fn stats(&self) -> PoolStats {
        let queue = &self.shared.queue;
        PoolStats {
            workers: queue.threads.load(Ordering::Relaxed),
            busy: queue.busy.load(Ordering::Relaxed),
            queued: queue.jobs.len(),
            ready: queue.ready.load(Ordering::Relaxed),
        }
    }

    /// The worker scripts end after their request, and start again: they load the PHP code again.
    /// The scripts of the requests compile again as the opcache sees them change
    /// (`opcache.validate_timestamps`).
    pub fn reload(&self) {
        self.shared.queue.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Stops the PHP threads once the queue is empty, then PHP. The senders taken with
    /// [`sender`](Self::sender) must be gone.
    pub fn shutdown(&self) {
        drop(self.jobs.lock().take());
        // The scaling thread sees the queue closed and starts no more.
        loop {
            let threads = std::mem::take(&mut *self.shared.threads.lock());
            if threads.is_empty() {
                break;
            }
            for thread in threads {
                let _ = thread.join();
            }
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
    /// The PHP threads running, or starting.
    threads: AtomicUsize,
    autoscale: Option<Autoscale>,
}

/// Starts a thread while requests wait and every thread is busy, until the queue closes.
fn scale_up(shared: &Shared, scale: Autoscale) {
    let queue = &shared.queue;
    while !queue.jobs.is_disconnected() {
        std::thread::sleep(Duration::from_millis(20));
        let threads = queue.threads.load(Ordering::Relaxed);
        if queue.jobs.is_empty() || threads >= scale.max || queue.busy.load(Ordering::Relaxed) < threads {
            continue;
        }
        if queue
            .threads
            .compare_exchange(threads, threads + 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            tracing::debug!("{} PHP threads: requests wait", threads + 1);
            if let Err(err) = shared.spawn() {
                queue.threads.fetch_sub(1, Ordering::Relaxed);
                tracing::error!("cannot start a PHP thread: {err}");
            }
        }
    }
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
        let context = match self.autoscale {
            None => JobSource::recv(&self.jobs)?,
            Some(scale) => loop {
                match self.jobs.recv_timeout(scale.idle) {
                    Ok(job) => break worker::context(job),
                    Err(flume::RecvTimeoutError::Disconnected) => return None,
                    // Idle: this thread ends, unless the pool is at its minimum.
                    Err(flume::RecvTimeoutError::Timeout) => {
                        let threads = self.threads.load(Ordering::Relaxed);
                        if threads > scale.min
                            && self
                                .threads
                                .compare_exchange(threads, threads - 1, Ordering::AcqRel, Ordering::Relaxed)
                                .is_ok()
                        {
                            tracing::debug!("{} PHP threads: one was idle", threads - 1);
                            return None;
                        }
                    }
                }
            },
        };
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
